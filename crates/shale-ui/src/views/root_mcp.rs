//! The form for MCP servers and the import of servers from other apps.

use std::collections::BTreeMap;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{AppContext as _, Context, Window};
use shale_core::mcp::REDACTED_PLACEHOLDER;
use shale_core::mcp_credentials::{
    credentials_kept_for_other_server, first_unresolved_arg, is_other_server,
    renumber_arg_placeholders, url_path_is_masked, without_saved_query,
};
use shale_core::{
    AppCommand, DEFAULT_MCP_TOOL_TIMEOUT_SECS, ExternalAppKind, MAX_MCP_TOOL_TIMEOUT_SECS,
    MIN_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpTransport, NotificationLevel,
};

use crate::state::{AppMode, ComposerMcpStatus, McpBlankValue, McpSecretsForm, SettingsTab};

use super::root_mcp_args::{
    join_mcp_args, mcp_secret_key_placeholder, mcp_target_placeholder, mcp_transport_secrets,
    quote_mcp_arg, slugify_mcp_server_id, split_mcp_args,
};
use super::{McpFormTransport, McpSecretRowInput, ShaleRootView};

impl ShaleRootView {
    /// Saved transport of the MCP server in the edit form, if there is one.
    fn edited_mcp_transport(&self) -> Option<&McpTransport> {
        let id = self.editing_mcp_server_id.as_deref()?;
        self.state
            .mcp_servers
            .iter()
            .find(|(cfg, _)| cfg.id == id)
            .map(|(cfg, _)| &cfg.transport)
    }

    /// What the MCP form currently does with saved secrets.
    pub(crate) fn mcp_secrets_form(&self, cx: &Context<Self>) -> McpSecretsForm {
        let Some(saved) = self.edited_mcp_transport() else {
            return McpSecretsForm::Add;
        };
        match (saved, self.mcp_form_transport) {
            (McpTransport::Stdio { .. }, McpFormTransport::Stdio)
            | (McpTransport::Http { .. }, McpFormTransport::Http) => {
                let is_other = self
                    .mcp_transport_in_form(cx)
                    .is_some_and(|entered| is_other_server(saved, &entered));
                if is_other {
                    McpSecretsForm::EditOtherServer
                } else {
                    McpSecretsForm::Edit
                }
            }
            _ => McpSecretsForm::EditOtherTransport,
        }
    }

    /// The transport as entered in the MCP form, or `None` without a command.
    fn mcp_transport_in_form(&self, cx: &Context<Self>) -> Option<McpTransport> {
        let inputs = self.mcp_editor_inputs.as_ref()?;
        let target = inputs.cmd.read(cx).value();
        let secrets = self.collect_mcp_secret_rows(cx);
        if self.mcp_form_transport == McpFormTransport::Http {
            return Some(McpTransport::Http {
                url: target.trim().to_owned(),
                headers: secrets,
            });
        }
        let mut parts = split_mcp_args(target.trim());
        if parts.is_empty() {
            return None;
        }
        let command = parts.remove(0);
        parts.extend(split_mcp_args(inputs.args.read(cx).value().trim()));
        Some(McpTransport::Stdio {
            command,
            args: parts,
            env: secrets,
        })
    }

    /// Updates what each MCP secret row says about leaving its value blank.
    pub(super) fn sync_mcp_secret_value_placeholders(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved_secrets = match (self.mcp_secrets_form(cx), self.edited_mcp_transport()) {
            (McpSecretsForm::Edit, Some(transport)) => Some(mcp_transport_secrets(transport)),
            _ => None,
        };
        for row in &self.mcp_secret_rows {
            // The store keeps a secret by the name that is in the form when saving.
            let key = row.key_input.read(cx).value().trim().to_owned();
            let renamed = row.saved_key.as_ref().is_some_and(|saved| *saved != key);
            // A server from a library file names secrets that nobody has entered yet.
            let is_saved = saved_secrets
                .and_then(|saved| saved.get(&key))
                .is_some_and(|value| value != REDACTED_PLACEHOLDER);
            let blank = if !renamed && is_saved {
                McpBlankValue::KeepsSaved
            } else if row.saved_key.is_some() {
                McpBlankValue::NotCarriedOver
            } else {
                McpBlankValue::New
            };
            let placeholder = self.state.mcp_secret_value_placeholder(blank);
            row.value_input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
            });
        }
    }

    /// Names of saved MCP secrets that saving the form would delete because their
    /// row has another name now and no value to store under it.
    fn renamed_mcp_secrets_without_value(&self, cx: &Context<Self>) -> Vec<String> {
        if !matches!(
            self.mcp_secrets_form(cx),
            McpSecretsForm::Edit | McpSecretsForm::EditOtherServer
        ) {
            return Vec::new();
        }
        let Some(saved_secrets) = self.edited_mcp_transport().map(mcp_transport_secrets) else {
            return Vec::new();
        };
        self.mcp_secret_rows
            .iter()
            .filter_map(|row| {
                let saved_key = row.saved_key.as_ref()?;
                let key = row.key_input.read(cx).value();
                let key = key.trim();
                // A row without a name is not saved at all, whatever its value is.
                let has_no_value =
                    key.is_empty() || row.value_input.read(cx).value().trim().is_empty();
                (key != saved_key && has_no_value && saved_secrets.contains_key(saved_key))
                    .then(|| saved_key.clone())
            })
            .collect()
    }

    /// Creates a key + masked-value secret row for the MCP add/edit form.
    pub(crate) fn make_mcp_secret_row(
        key: &str,
        transport: McpFormTransport,
        is_existing: bool,
        val_placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> McpSecretRowInput {
        let key_placeholder = mcp_secret_key_placeholder(transport);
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
        let key_changes = cx.subscribe_in(
            &key_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.sync_mcp_secret_value_placeholders(window, cx);
                }
            },
        );
        McpSecretRowInput {
            key_input,
            value_input,
            saved_key: is_existing.then(|| key.to_owned()),
            _key_changes: key_changes,
        }
    }

    /// Appends a fresh empty key + masked-value row to the MCP secrets list.
    pub(crate) fn add_mcp_secret_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let row = Self::make_mcp_secret_row(
            "",
            self.mcp_form_transport,
            false,
            self.state.mcp_secret_value_placeholder(McpBlankValue::New),
            window,
            cx,
        );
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
    fn collect_mcp_secret_rows(&self, cx: &Context<Self>) -> BTreeMap<String, String> {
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

    /// Refreshes transport-specific placeholders on the MCP endpoint and existing secret key inputs
    /// without clearing user-typed values or modifying masked secret values.
    fn sync_mcp_form_transport_placeholders(
        &self,
        transport: McpFormTransport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_placeholder = mcp_target_placeholder(transport);
        if let Some(inputs) = &self.mcp_editor_inputs {
            inputs.cmd.update(cx, |s, cx| {
                s.set_placeholder(target_placeholder, window, cx)
            });
        }
        let key_placeholder = mcp_secret_key_placeholder(transport);
        for row in &self.mcp_secret_rows {
            row.key_input
                .update(cx, |s, cx| s.set_placeholder(key_placeholder, window, cx));
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
    }

    /// Resets the MCP add/edit form fields, secret rows, and transport placeholders back to Stdio.
    fn reset_mcp_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp_form_transport = McpFormTransport::Stdio;
        let Some(inputs) = &self.mcp_editor_inputs else {
            // The form was never opened. Opening it creates blank Stdio fields.
            self.mcp_secret_rows.clear();
            return;
        };
        inputs.name.update(cx, |s, cx| s.set_value("", window, cx));
        inputs.cmd.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_placeholder(mcp_target_placeholder(McpFormTransport::Stdio), window, cx);
        });
        inputs.args.update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .timeout
            .update(cx, |s, cx| s.set_value("", window, cx));
        inputs
            .client_id
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.mcp_secret_rows = vec![Self::make_mcp_secret_row(
            "",
            McpFormTransport::Stdio,
            false,
            self.state.mcp_secret_value_placeholder(McpBlankValue::New),
            window,
            cx,
        )];
    }

    /// Switches the active transport mode (`Stdio` vs `Http`) in the MCP add/edit form and
    /// refreshes transport-specific placeholders on existing inputs.
    pub(crate) fn set_mcp_form_transport(
        &mut self,
        transport: McpFormTransport,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mcp_form_transport = transport;
        self.sync_mcp_form_transport_placeholders(transport, window, cx);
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

        self.ensure_mcp_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .mcp_editor_inputs
            .as_ref()
            .expect("MCP editor inputs initialized");
        let name_in = inputs.name.clone();
        let cmd_in = inputs.cmd.clone();
        let args_in = inputs.args.clone();
        let timeout_in = inputs.timeout.clone();
        let client_id_in = inputs.client_id.clone();

        let new_placeholder = self.state.mcp_secret_value_placeholder(McpBlankValue::New);
        let saved_placeholder = self
            .state
            .mcp_secret_value_placeholder(McpBlankValue::KeepsSaved);
        self.editing_mcp_server_id = Some(cfg.id.clone());
        name_in.update(cx, |s, cx| s.set_value(cfg.name.clone(), window, cx));
        let timeout_str = cfg
            .tool_timeout_secs
            .map(|secs| secs.to_string())
            .unwrap_or_default();
        timeout_in.update(cx, |s, cx| s.set_value(timeout_str, window, cx));
        let client_id = self.mcp_oauth_client_id(&cfg.id);
        client_id_in.update(cx, |s, cx| s.set_value(client_id, window, cx));

        match cfg.transport {
            McpTransport::Stdio { command, args, env } => {
                self.mcp_form_transport = McpFormTransport::Stdio;
                let quoted_cmd = quote_mcp_arg(&command);
                let quoted_args = join_mcp_args(&args);
                cmd_in.update(cx, |s, cx| {
                    s.set_value(quoted_cmd, window, cx);
                    s.set_placeholder(mcp_target_placeholder(McpFormTransport::Stdio), window, cx);
                });
                args_in.update(cx, |s, cx| s.set_value(quoted_args, window, cx));
                self.mcp_secret_rows = if env.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Stdio,
                        false,
                        new_placeholder,
                        window,
                        cx,
                    )]
                } else {
                    env.keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(
                                k,
                                McpFormTransport::Stdio,
                                true,
                                saved_placeholder,
                                window,
                                cx,
                            )
                        })
                        .collect()
                };
            }
            McpTransport::Http { url, headers } => {
                self.mcp_form_transport = McpFormTransport::Http;
                cmd_in.update(cx, |s, cx| {
                    s.set_value(url, window, cx);
                    s.set_placeholder(mcp_target_placeholder(McpFormTransport::Http), window, cx);
                });
                args_in.update(cx, |s, cx| s.set_value("", window, cx));
                self.mcp_secret_rows = if headers.is_empty() {
                    vec![Self::make_mcp_secret_row(
                        "",
                        McpFormTransport::Http,
                        false,
                        new_placeholder,
                        window,
                        cx,
                    )]
                } else {
                    headers
                        .keys()
                        .map(|k| {
                            Self::make_mcp_secret_row(
                                k,
                                McpFormTransport::Http,
                                true,
                                saved_placeholder,
                                window,
                                cx,
                            )
                        })
                        .collect()
                };
            }
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
        cx.notify();
    }

    /// Pre-registered OAuth client ID known for `server_id`, or an empty string.
    fn mcp_oauth_client_id(&self, server_id: &str) -> String {
        self.state
            .mcp_auth
            .iter()
            .find(|auth| auth.server_id == server_id)
            .and_then(|auth| auth.client_id.clone())
            .unwrap_or_default()
    }

    /// Cancels editing an MCP server and clears all form fields.
    pub(crate) fn cancel_edit_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_mcp_server_id = None;
        self.reset_mcp_form(window, cx);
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
        self.ensure_mcp_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .mcp_editor_inputs
            .as_ref()
            .expect("MCP editor inputs initialized");
        let name = inputs.name.read(cx).value().trim().to_owned();
        let raw_target = inputs.cmd.read(cx).value().trim().to_owned();
        let raw_timeout = inputs.timeout.read(cx).value().trim().to_owned();
        let client_id = inputs.client_id.read(cx).value().trim().to_owned();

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

        if use_http && !(raw_target.starts_with("http://") || raw_target.starts_with("https://")) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid MCP HTTP URL",
                "HTTP MCP server URLs must start with http:// or https://.",
            );
            cx.notify();
            return;
        }
        let Some(transport) = self.mcp_transport_in_form(cx) else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP command required",
                "Enter an executable command for this stdio MCP server.",
            );
            cx.notify();
            return;
        };

        // The form never sees saved values, so it cannot move one to another name.
        let renamed_secrets = self.renamed_mcp_secrets_without_value(cx);
        // Checked before anything is sent: the engine connects right after saving.
        let mut kept = self.edited_mcp_transport().map_or_else(Vec::new, |saved| {
            credentials_kept_for_other_server(saved, &transport)
        });
        if self.mcp_secrets_form(cx) == McpSecretsForm::EditOtherServer {
            kept.extend(renamed_secrets.iter().cloned());
        }
        if !kept.is_empty() {
            let mut query_note = "";
            if let McpTransport::Http { url, .. } = &transport
                && let Some(base) = without_saved_query(url)
            {
                // Without it, saving the old address again deletes the saved query.
                query_note = " The hidden query was removed from the URL field, so enter it again too if you go back to the old address.";
                let base = base.to_owned();
                self.new_mcp_cmd_input()
                    .update(cx, |input, cx| input.set_value(base, window, cx));
            }
            self.sync_mcp_secret_value_placeholders(window, cx);
            self.state.push_notification(
                NotificationLevel::Warning,
                "Enter the credentials again",
                format!(
                    "Nothing was saved. Credentials saved for one server are not used for another, because that would hand them to a different recipient. Enter these again if the new server needs them, or remove them: {}.{query_note} Cancel to keep the server as it was.",
                    kept.join(", ")
                ),
            );
            cx.notify();
            return;
        }
        if !renamed_secrets.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Enter the renamed secret again",
                format!(
                    "Nothing was saved. The secret stored for {} cannot be moved to another name. Enter the new name and the value again, restore the old name to keep the secret, or remove the row to delete it.",
                    renamed_secrets.join(", ")
                ),
            );
            cx.notify();
            return;
        }

        // The form shows stored credentials as placeholders. Check that they can
        // still be resolved while the user's input is intact.
        let stored = self.editing_mcp_server_id.as_deref().and_then(|id| {
            let mut servers = self.state.mcp_servers.iter();
            servers.find(|(c, _)| c.id == id).map(|(c, _)| &c.transport)
        });
        let unresolved = match (&transport, stored) {
            (McpTransport::Stdio { args, .. }, Some(McpTransport::Stdio { args: old, .. })) => {
                first_unresolved_arg(old, args).is_some()
            }
            (McpTransport::Stdio { args, .. }, _) => first_unresolved_arg(&[], args).is_some(),
            (McpTransport::Http { url, .. }, stored) => {
                let base = |url: &str| url.split(['?', '#']).next().unwrap_or("").to_owned();
                url_path_is_masked(url)
                    && !matches!(stored, Some(McpTransport::Http { url: old, .. }) if base(old) == base(url))
            }
        };
        if unresolved {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Re-enter MCP credential",
                "The flag or text around a [REDACTED] placeholder was changed, so the stored credential no longer applies. Replace the placeholder with the credential and save again.",
            );
            cx.notify();
            return;
        }

        let mut keys_without_value: Vec<String> = Vec::new();
        let (id, enabled) = if let Some(edit_id) = self.editing_mcp_server_id.take() {
            let existing = self
                .state
                .mcp_servers
                .iter()
                .find(|(c, _)| c.id == edit_id)
                .map(|(c, _)| c);
            // Environment variables and headers are stored separately, so the store
            // keeps no value across a change of the transport.
            if let Some(prev) = existing
                && std::mem::discriminant(&prev.transport) != std::mem::discriminant(&transport)
            {
                keys_without_value = mcp_transport_secrets(&transport)
                    .iter()
                    .filter(|(_, value)| value.is_empty())
                    .map(|(key, _)| key.clone())
                    .collect();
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
        let mut redacted = config.redacted_for_ui();
        if let McpTransport::Stdio { args, .. } = &mut redacted.transport {
            // The store numbers them by position too. Editing the server again
            // before its snapshot arrives must not name another argument.
            *args = renumber_arg_placeholders(args);
        }

        self.reset_mcp_form(window, cx);

        if let Some((existing_cfg, _)) = self.state.mcp_servers.iter_mut().find(|(c, _)| c.id == id)
        {
            *existing_cfg = redacted;
        } else {
            self.state
                .mcp_servers
                .push((redacted, shale_core::McpServerStatus::Disconnected));
        }

        self.emit_command(AppCommand::SaveMcpServer { config });
        if use_http && client_id != self.mcp_oauth_client_id(&id) {
            self.emit_command(AppCommand::SetMcpOAuthClientId {
                server_id: id,
                client_id: (!client_id.is_empty()).then_some(client_id),
            });
        }
        if !keys_without_value.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "MCP server transport changed",
                format!(
                    "Secrets saved for the previous transport of \"{name}\" are not carried over. Edit the server and enter a value for: {}.",
                    keys_without_value.join(", ")
                ),
            );
        }
        // The engine reports success once the keychain has accepted the secrets, and
        // whether they are kept for this session only.
        cx.notify();
    }

    /// Emits [`AppCommand::ImportDefaultExternalConfig`]; the engine resolves the app's
    /// platform-standard config path, which depends on the process environment.
    pub(crate) fn import_mcp_from_external_app(
        &mut self,
        app: ExternalAppKind,
        cx: &mut Context<Self>,
    ) {
        self.emit_command(AppCommand::ImportDefaultExternalConfig { app });
        cx.notify();
    }

    /// Pauses all enabled MCP servers, or brings back those that were paused.
    ///
    /// With nothing to bring back it opens the list of servers: enabling one is the
    /// user's decision, because a local server runs as a program with their rights.
    pub(crate) fn toggle_composer_mcp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paused = match self.state.composer_mcp_status() {
            ComposerMcpStatus::On { .. } => true,
            ComposerMcpStatus::Paused { .. } => false,
            ComposerMcpStatus::NoneEnabled => {
                self.state.settings_tab = SettingsTab::Mcp;
                self.set_mode(AppMode::Settings, window, cx);
                return;
            }
        };
        // Show the expected result now. The engine reports the real one.
        if paused {
            self.state.mcp_paused_servers.clear();
            for (config, _) in &mut self.state.mcp_servers {
                if std::mem::take(&mut config.enabled) {
                    self.state.mcp_paused_servers.push(config.id.clone());
                }
            }
        } else {
            let resumed = std::mem::take(&mut self.state.mcp_paused_servers);
            for (config, _) in &mut self.state.mcp_servers {
                config.enabled |= resumed.contains(&config.id);
            }
        }
        self.emit_command(AppCommand::SetMcpServersPaused { paused });
        cx.notify();
    }
}
