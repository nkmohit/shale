//! Command lines, names and placeholders of the form for MCP servers.

use std::collections::BTreeMap;

use shale_core::{McpServerConfig, McpTransport};

use super::McpFormTransport;

/// Returns the transport-specific placeholder for the MCP command/endpoint input.
pub(crate) fn mcp_target_placeholder(transport: McpFormTransport) -> &'static str {
    match transport {
        McpFormTransport::Stdio => "Command (e.g. npx -y @modelcontextprotocol/server-memory)",
        McpFormTransport::Http => "Endpoint URL (e.g. https://mcp.example.com/mcp)",
    }
}

/// Returns the transport-specific placeholder for an MCP secret row key input.
pub(crate) fn mcp_secret_key_placeholder(transport: McpFormTransport) -> &'static str {
    match transport {
        McpFormTransport::Stdio => "ENV_KEY (e.g. GITHUB_TOKEN)",
        McpFormTransport::Http => "Header-Name (e.g. Authorization)",
    }
}

/// Secret values of `transport` by key: environment variables or HTTP headers.
pub(super) fn mcp_transport_secrets(transport: &McpTransport) -> &BTreeMap<String, String> {
    match transport {
        McpTransport::Stdio { env, .. } => env,
        McpTransport::Http { headers, .. } => headers,
    }
}

/// Quotes a single stdio command or argument token so [`split_mcp_args`] reconstructs it
/// losslessly.
///
/// Any empty token or token containing whitespace, single/double quotes, or backslashes is
/// quoted. Single quotes are preferred when the token contains no `'`, double quotes when it
/// contains `'` but no `"`, and POSIX-style `'a'"'"'b'` concatenation when it contains both.
pub(crate) fn quote_mcp_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_owned();
    }
    let needs_quote = arg
        .chars()
        .any(|c| c.is_whitespace() || c == '\'' || c == '"' || c == '\\');
    if !needs_quote {
        return arg.to_owned();
    }
    if !arg.contains('\'') {
        format!("'{arg}'")
    } else if !arg.contains('"') {
        format!("\"{arg}\"")
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

/// Joins stdio arguments into a single string that round-trips losslessly through
/// [`split_mcp_args`].
pub(crate) fn join_mcp_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_mcp_arg(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Splits a stdio command/arguments string respecting single and double quotes.
pub(crate) fn split_mcp_args(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;

    for ch in raw.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                token_started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                token_started = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if token_started || !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if token_started || !current.is_empty() {
        out.push(current);
    }
    out
}

/// Generates a stable, unique lowercase slug ID for a newly added MCP server.
pub(crate) fn slugify_mcp_server_id(
    name: &str,
    existing: &[(McpServerConfig, shale_core::McpServerStatus)],
) -> String {
    let mut base = String::new();
    let mut last_dash = false;
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch);
            last_dash = false;
        } else if !last_dash && !base.is_empty() {
            base.push('-');
            last_dash = true;
        }
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.is_empty() {
        base.push_str("mcp-server");
    }

    if !existing.iter().any(|(c, _)| c.id == base) {
        return base;
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{base}-{suffix}");
        if !existing.iter().any(|(c, _)| c.id == candidate) {
            return candidate;
        }
        suffix += 1;
    }
}
