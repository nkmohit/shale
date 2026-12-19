//! MCP server add/edit/delete form actions, external config import, and stdio argument helpers.

use std::collections::BTreeMap;

use gpui_kit::component::input::InputState;
use gpui_kit::{AppContext as _, Context, Window};
use shale_core::{
    AppCommand, DEFAULT_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS,
    MIN_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpTransport, NotificationLevel,
};

use super::{McpExternalImportSource, McpFormTransport, McpSecretRowInput, ShaleRootView};

impl ShaleRootView {
    /// Creates a key + masked-value secret row for the MCP add/edit form.
    pub(super) fn make_mcp_secret_row(
        key: &str,
        transport: McpFormTransport,
        is_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> McpSecretRowInput {
        let key_placeholder = match transport {
            McpFormTransport::Stdio => "ENV_KEY (e.g. GITHUB_TOKEN)",
            McpFormTransport::Http => "Header-Name (e.g. Authorization)",
        };
        let val_placeholder = if is_existing {
            "Leave blank to keep existing secret"
        } else {
            "Secret value (masked)"
        };
        let key_owned = key.to_owned();
        let key_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(key_placeholder)
                .default_value(key_owned)
        });
        let value_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(val_placeholder)
                .masked(true)
        });
        McpSecretRowInput {
            key_input,
            value_input,
        }
    }

    /// Appends a fresh empty key + masked-value row to the MCP secrets list.
    pub(crate) fn add_mcp_secret_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = Self::make_mcp_secret_row("", self.mcp_form_transport, false, window, cx);
        self.mcp_secret_rows.push(row);
        cx.notify();
    }

    /// Removes the MCP secret row at `idx` (leaving 0 rows if the user removes the last secret).
    pub(crate) fn remove_mcp_secret_row(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.mcp_secret_rows.len() {
            self.mcp_secret_rows.remove(idx);
            cx.notify();
        }
    }

    /// Collects non-empty keys and their masked values from [`Self::mcp_secret_rows`].
    pub(super) fn collect_mcp_secret_rows(&self, cx: &Context<Self>) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for row in &self.mcp_secret_rows {
            let key = row.key_input.read(cx).value().trim().to_owned();
            if key.is_empty() {
                continue;
            }
            let val = row.value_input.read(cx).value().trim().to_owned();
            map.insert(key, val);
        }
        map
    }

    /// Switches the active transport mode (`Stdio` vs `Http`) in the MCP add/edit form.
    pub(crate) fn set_mcp_form_transport(
        &mut self,
        transport: McpFormTransport,
        cx: &mut Context<Self>,
    ) {
        self.mcp_form_transport = transport;
        cx.notify();
    }

    /// Loads an existing MCP server into the Add/Edit form for editing.
    ///
    /// Stdio command and arguments are shell-quoted so Edit → Save round-trips whitespace, quotes,
    /// and Windows backslashes losslessly. Existing env var or HTTP header keys are pre-populated
    /// with blank masked value inputs so leaving them blank preserves their existing OS keychain
    /// secrets on save while removing a row deletes the secret.
    pub(crate) fn begin_edit_mcp_server(
        &mut self,
        server_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cfg) = self
            .state
            .mcp_servers
            .iter()
            .find(|(c, _)| c.id == server_id)
            .map(|(c, _)| c.clone())
        else {
            return;
        };

        self.editing_mcp_server_id = Some(cfg.id.clone());
        self.new_mcp_name_input
            .update(cx, |s, cx| s.set_value(cfg.name.clone(), window, cx));
        let timeout_str = cfg
            .tool_timeout_secs
            .map(|secs| secs.to_string())
            .unwrap_or_default();
        self.new_mcp_timeout_input
            .update(cx, |s, cx| s.set_value(timeout_str, window, cx));

        match cfg.transport {
            McpTransport::Stdio { command, args, env } => {
                self.mcp_form_transport = McpFormTransport::Stdio;
                let quoted_cmd = quote_mcp_arg(&command);
                let quoted_args = join_mcp_args(&args);
                self.new_mcp_cmd_input
                    .update(cx, |s, cx| s.set_value(quoted_cmd, window, cx));
                self.new_mcp_args_input
                    .update(cx, |s, cx| s.set_value(quoted_args, window, cx));
                self.mcp_secret_rows = if env.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Stdio,
                        false,
                        window,
                        cx,
                    )]
                } else {
                    env.keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(k, McpFormTransport::Stdio, true, window, cx)
                        })
                        .collect()
                };
            }
            McpTransport::Http { url, headers } => {
                self.mcp_form_transport = McpFormTransport::Http;
                self.new_mcp_cmd_input
                    .update(cx, |s, cx| s.set_value(url, window, cx));
                self.new_mcp_args_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_secret_rows = if headers.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Http,
                        false,
                        window,
                        cx,
                    )]
                } else {
                    headers
                        .keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(k, McpFormTransport::Http, true, window, cx)
                        })
                        .collect()
                };
            }
        }
        cx.notify();
    }

    /// Cancels editing an MCP server and clears all form fields.
    pub(crate) fn cancel_edit_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_mcp_server_id = None;
        self.mcp_form_transport = McpFormTransport::Stdio;
        self.new_mcp_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_cmd_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_timeout_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_secret_rows = vec![Self::make_mcp_secret_row(
            "",
            McpFormTransport::Stdio,
            false,
            window,
            cx,
        )];
        cx.notify();
    }

    /// Deletes an MCP server by ID, clearing the edit form if that server was being edited.
    pub(crate) fn delete_mcp_server(
        &mut self,
        server_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.mcp_servers.retain(|(c, _)| c.id != server_id);
        if self.editing_mcp_server_id.as_deref() == Some(server_id) {
            self.cancel_edit_mcp_server(window, cx);
        }
        self.emit_command(AppCommand::DeleteMcpServer {
            server_id: server_id.to_owned(),
        });
        cx.notify();
    }

    /// Adds or updates an MCP server via [`AppCommand::SaveMcpServer`], routing env/header secrets
    /// to the engine's OS keychain store and storing only a redacted copy in UI state.
    pub(crate) fn submit_add_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_mcp_name_input.read(cx).value().trim().to_owned();
        let raw_target = self.new_mcp_cmd_input.read(cx).value().trim().to_owned();
        let raw_args = self.new_mcp_args_input.read(cx).value().trim().to_owned();
        let raw_timeout = self
            .new_mcp_timeout_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let secrets = self.collect_mcp_secret_rows(cx);

        if name.is_empty() || raw_target.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP details required",
                "Enter both a server name and stdio command or HTTP URL.",
            );
            cx.notify();
            return;
        }

        let tool_timeout_secs = if raw_timeout.is_empty() {
            None
        } else {
            match raw_timeout.parse::<u64>() {
                Ok(secs)
                    if (MIN_MCP_TOOL_TIMEOUT_SECS..=MAX_MCP_TOOL_TIMEOUT_SECS).contains(&secs) =>
                {
                    Some(secs)
                }
                _ => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid MCP tool timeout",
                        format!(
                            "Tool timeout must be a whole number between {MIN_MCP_TOOL_TIMEOUT_SECS} and {MAX_MCP_TOOL_TIMEOUT_SECS} seconds, or left blank for the {DEFAULT_MCP_TOOL_TIMEOUT_SECS}s default."
                        ),
                    );
                    cx.notify();
                    return;
                }
            }
        };

        let use_http = self.mcp_form_transport == McpFormTransport::Http;
        if !use_http && (raw_target.starts_with("http://") || raw_target.starts_with("https://")) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Switch transport to HTTP",
                "HTTP/HTTPS URLs require the HTTP transport mode. Select HTTP above and save again.",
            );
            cx.notify();
            return;
        }

        let transport = if use_http {
            if !(raw_target.starts_with("http://") || raw_target.starts_with("https://")) {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Invalid MCP HTTP URL",
                    "HTTP MCP server URLs must start with http:// or https://.",
                );
                cx.notify();
                return;
            }
            McpTransport::Http {
                url: raw_target,
                headers: secrets,
            }
        } else {
            let mut parts = split_mcp_args(&raw_target);
            if parts.is_empty() {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "MCP command required",
                    "Enter an executable command for this stdio MCP server.",
                );
                cx.notify();
                return;
            }
            let command = parts.remove(0);
            parts.extend(split_mcp_args(&raw_args));
            McpTransport::Stdio {
                command,
                args: parts,
                env: secrets,
            }
        };

        let is_edit = self.editing_mcp_server_id.is_some();
        let mut target_changed_with_kept_secrets = false;
        let (id, enabled) = if let Some(edit_id) = self.editing_mcp_server_id.take() {
            let existing = self
                .state
                .mcp_servers
                .iter()
                .find(|(c, _)| c.id == edit_id)
                .map(|(c, _)| c);
            if let Some(prev) = existing {
                let has_kept_secret = match &transport {
                    McpTransport::Stdio { env, .. } => env.values().any(String::is_empty),
                    McpTransport::Http { headers, .. } => headers.values().any(String::is_empty),
                };
                if has_kept_secret {
                    target_changed_with_kept_secrets = match (&prev.transport, &transport) {
                        (
                            McpTransport::Stdio { command: old_c, .. },
                            McpTransport::Stdio { command: new_c, .. },
                        ) => old_c != new_c,
                        (
                            McpTransport::Http { url: old_u, .. },
                            McpTransport::Http { url: new_u, .. },
                        ) => !mcp_http_origin(old_u).eq_ignore_ascii_case(mcp_http_origin(new_u)),
                        _ => true,
                    };
                }
            }
            let existing_enabled = existing.is_none_or(|c| c.enabled);
            (edit_id, existing_enabled)
        } else {
            (slugify_mcp_server_id(&name, &self.state.mcp_servers), true)
        };

        let config = McpServerConfig {
            id: id.clone(),
            name: name.clone(),
            transport,
            enabled,
            tool_timeout_secs,
        };
        let redacted = config.redacted_for_ui();

        self.mcp_form_transport = McpFormTransport::Stdio;
        self.new_mcp_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_cmd_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_args_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_mcp_timeout_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_secret_rows = vec![Self::make_mcp_secret_row(
            "",
            McpFormTransport::Stdio,
            false,
            window,
            cx,
        )];

        if let Some((existing_cfg, _)) = self.state.mcp_servers.iter_mut().find(|(c, _)| c.id == id)
        {
            *existing_cfg = redacted;
        } else {
            self.state
                .mcp_servers
                .push((redacted, shale_core::McpServerStatus::Disconnected));
        }

        self.emit_command(AppCommand::SaveMcpServer { config });
        if target_changed_with_kept_secrets {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP server updated (target changed)",
                format!(
                    "Saved \"{name}\". Existing secrets were kept for the new target — remove or rotate them if they should not be shared."
                ),
            );
        } else {
            self.state.push_notification(
                NotificationLevel::Success,
                if is_edit {
                    "MCP server updated"
                } else {
                    "MCP server added"
                },
                format!("Saved MCP server \"{name}\"."),
            );
        }
        cx.notify();
    }

    /// Emits [`AppCommand::ImportExternalConfig`] for a platform-standard external AI tool config
    /// path (metadata-only path construction; zero disk I/O in `shale-ui`).
    pub(crate) fn import_mcp_from_external_source(
        &mut self,
        source: McpExternalImportSource,
        cx: &mut Context<Self>,
    ) {
        let Some(source_path) = default_external_config_path_for(source) else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Home directory unavailable",
                "Could not locate your home directory. Enter the config file path manually below.",
            );
            cx.notify();
            return;
        };
        self.emit_command(AppCommand::ImportExternalConfig { source_path });
        cx.notify();
    }

    /// Toggles MCP tools on/off for outgoing turns using secret-isolated [`AppCommand::SetMcpServerEnabled`].
    pub(crate) fn toggle_composer_mcp(&mut self, cx: &mut Context<Self>) {
        let next_enabled = !self.state.mcp_enabled_in_composer;
        self.state.mcp_enabled_in_composer = next_enabled;

        if !next_enabled {
            self.state.mcp_previously_enabled_servers.clear();
            let mut to_toggle = Vec::new();
            for (cfg, _) in &mut self.state.mcp_servers {
                if cfg.enabled {
                    self.state
                        .mcp_previously_enabled_servers
                        .insert(cfg.id.clone());
                    cfg.enabled = false;
                    to_toggle.push(cfg.id.clone());
                }
            }
            for server_id in to_toggle {
                self.emit_command(AppCommand::SetMcpServerEnabled {
                    server_id,
                    enabled: false,
                });
            }
        } else {
            let restore_all = self.state.mcp_previously_enabled_servers.is_empty();
            let mut to_toggle = Vec::new();
            for (cfg, _) in &mut self.state.mcp_servers {
                if restore_all || self.state.mcp_previously_enabled_servers.contains(&cfg.id) {
                    cfg.enabled = true;
                    to_toggle.push(cfg.id.clone());
                }
            }
            for server_id in to_toggle {
                self.emit_command(AppCommand::SetMcpServerEnabled {
                    server_id,
                    enabled: true,
                });
            }
        }
        cx.notify();
    }
}

/// Computes the platform-standard external config path for an AI tool without performing any
/// filesystem I/O. Returns `None` if no home / roaming config directory environment variable is set.
pub(crate) fn default_external_config_path_for(source: McpExternalImportSource) -> Option<String> {
    let home = || {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(std::path::PathBuf::from)
    };
    let windows_roaming_dir = || {
        std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .or_else(|| home().map(|h| h.join("AppData").join("Roaming")))
    };

    let path = match source {
        McpExternalImportSource::ClaudeDesktop => {
            if cfg!(target_os = "macos") {
                home()?
                    .join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json")
            } else if cfg!(target_os = "windows") {
                windows_roaming_dir()?
                    .join("Claude")
                    .join("claude_desktop_config.json")
            } else {
                home()?
                    .join(".config")
                    .join("Claude")
                    .join("claude_desktop_config.json")
            }
        }
        McpExternalImportSource::Cursor => home()?.join(".cursor").join("mcp.json"),
        McpExternalImportSource::VsCode => {
            if cfg!(target_os = "macos") {
                home()?
                    .join("Library")
                    .join("Application Support")
                    .join("Code")
                    .join("User")
                    .join("mcp.json")
            } else if cfg!(target_os = "windows") {
                windows_roaming_dir()?
                    .join("Code")
                    .join("User")
                    .join("mcp.json")
            } else {
                home()?
                    .join(".config")
                    .join("Code")
                    .join("User")
                    .join("mcp.json")
            }
        }
        McpExternalImportSource::Zed => {
            if cfg!(target_os = "windows") {
                windows_roaming_dir()?.join("Zed").join("settings.json")
            } else {
                home()?.join(".config").join("zed").join("settings.json")
            }
        }
    };

    Some(path.to_string_lossy().into_owned())
}

/// Extracts the `scheme://authority` prefix from an HTTP(S) URL for target-change comparison.
fn mcp_http_origin(url: &str) -> &str {
    if let Some(scheme_end) = url.find("://") {
        let after_scheme = &url[scheme_end + 3..];
        let host_end = after_scheme
            .find(['/', '?', '#'])
            .map_or(url.len(), |idx| scheme_end + 3 + idx);
        &url[..host_end]
    } else {
        url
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

#[cfg(test)]
mod mcp_form_tests {
    use super::*;

    #[test]
    fn split_mcp_args_handles_whitespace_and_quotes() {
        assert_eq!(
            split_mcp_args("-y @modelcontextprotocol/server-filesystem '/tmp/my dir'"),
            vec![
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/tmp/my dir"
            ]
        );
        assert_eq!(
            split_mcp_args("npx \"--flag=hello world\""),
            vec!["npx", "--flag=hello world"]
        );
    }

    #[test]
    fn join_mcp_args_round_trips_spaces_quotes_and_windows_paths() {
        let cases = vec![
            vec![
                "-y".to_owned(),
                "@modelcontextprotocol/server-filesystem".to_owned(),
                "/tmp/my dir".to_owned(),
            ],
            vec![
                r"C:\Program Files\nodejs\npx.cmd".to_owned(),
                "--name=O'Brien".to_owned(),
                r#"--msg="hello world""#.to_owned(),
                r#"both'single"and"double"#.to_owned(),
                String::new(),
            ],
        ];
        for tokens in cases {
            let joined = join_mcp_args(&tokens);
            assert_eq!(
                split_mcp_args(&joined),
                tokens,
                "round-trip failed for joined={joined:?}"
            );
        }

        // Command with spaces & backslashes also round-trips cleanly via quote_mcp_arg.
        let win_cmd = r"C:\Program Files\nodejs\npx.cmd";
        assert_eq!(split_mcp_args(&quote_mcp_arg(win_cmd)), vec![win_cmd]);
    }

    #[test]
    fn mcp_http_origin_extracts_scheme_and_authority() {
        assert_eq!(
            mcp_http_origin("https://api.example.com:8443/v1/mcp?token=abc"),
            "https://api.example.com:8443"
        );
        assert_eq!(
            mcp_http_origin("http://localhost:3000"),
            "http://localhost:3000"
        );
    }

    #[test]
    fn slugify_mcp_server_id_deduplicates_collisions() {
        let existing = vec![(
            McpServerConfig {
                id: "memory".into(),
                name: "Memory".into(),
                transport: McpTransport::Stdio {
                    command: "npx".into(),
                    args: vec![],
                    env: BTreeMap::new(),
                },
                enabled: true,
                tool_timeout_secs: None,
            },
            shale_core::McpServerStatus::Disconnected,
        )];
        assert_eq!(slugify_mcp_server_id("Memory", &existing), "memory-2");
        assert_eq!(slugify_mcp_server_id("!!!", &existing), "mcp-server");
    }
}
