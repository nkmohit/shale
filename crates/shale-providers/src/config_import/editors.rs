//! Importers for Claude Desktop, Cursor and VS Code.

use shale_core::events::ExternalAppKind;

use crate::error::ProviderError;

use super::ImportedMcpServer;
use super::mcp_entry::{
    McpServersWithWarnings, import_server_map, parse_config_root, parse_mcp_entry,
};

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

pub(super) fn parse_claude_desktop_mcp_json(
    json_str: &str,
) -> Result<McpServersWithWarnings, ProviderError> {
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

pub(super) fn parse_cursor_mcp_json(
    json_str: &str,
) -> Result<McpServersWithWarnings, ProviderError> {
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

pub(super) fn parse_vscode_mcp_json(
    json_str: &str,
) -> Result<McpServersWithWarnings, ProviderError> {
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

/// Parses a single MCP server configuration JSON object (such as the payload of a
/// `shale://mcp/install` deep link) with full SSRF, scheme, control-character,
/// placeholder, and secret-isolation checks.
///
/// The returned server always has `enabled` forced to `false` so callers require
/// an explicit enable step after review.
///
/// # Errors
/// Returns [`ProviderError::InvalidConfig`] if the JSON or entry is invalid or rejected.
pub fn parse_mcp_server_json(
    name: &str,
    json_str: &str,
) -> Result<ImportedMcpServer, ProviderError> {
    let root = parse_config_root("MCP install link", json_str, false)?;
    let mut server = parse_mcp_entry(
        ExternalAppKind::Cursor,
        name,
        &serde_json::Value::Object(root),
        true,
    )?;
    server.enabled = false;
    Ok(server)
}
