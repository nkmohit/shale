//! MCP servers: status, tools, permissions, requests and secrets.

use shale_core::late_keychain_note;
use shale_core::mcp::parse_scoped_tool_key;
use shale_core::{Attachment, McpRequestId, McpServerStatus, McpToolAnnotations, McpToolHint};

use crate::distinct_names::distinct_names;

use crate::theme::count_label;

use super::ShaleUiState;
use super::drafts::text_below_draft;

/// MCP prompt or resource request whose reply has not arrived yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMcpRequest {
    pub id: McpRequestId,
    /// `"{server}: {prompt or URI}"`, shown while loading and on failure.
    pub label: String,
}

/// What the MCP button in the composer shows and does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposerMcpStatus {
    /// At least one server is enabled. The button pauses all enabled servers.
    On { servers: usize },
    /// Every server is off and the button brings back the ones that it paused.
    Paused { servers: usize },
    /// Every server is off and the button has none to bring back, so it opens the list.
    NoneEnabled,
}

impl ComposerMcpStatus {
    /// Tooltip and screen reader name: the state, then what pressing the button does.
    #[must_use]
    pub fn label(self, tool_count: usize) -> String {
        match self {
            Self::On { servers } => format!(
                "MCP is on: {} from {}. Press to turn off.",
                count_label(tool_count as u64, "tool", "tools"),
                count_label(servers as u64, "server", "servers")
            ),
            Self::Paused { servers } => format!(
                "MCP is off. Press to turn on {} that this button turned off.",
                count_label(servers as u64, "server", "servers")
            ),
            Self::NoneEnabled => {
                "MCP is off: no server is enabled. Press to open the list of servers.".into()
            }
        }
    }
}

/// One tool of an MCP server as listed in Settings, with its approval setting.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolPermission {
    pub name: String,
    /// Title and hints as the server reports them, unverified.
    pub title: Option<String>,
    pub hints: Vec<McpToolHint>,
    /// The [`McpToolSpec::approval_binding`] that the row stands for, or `None`
    /// while the server does not offer the tool. A grant is given for this value,
    /// not for whatever the server offers at the time of the click.
    pub definition: Option<serde_json::Value>,
    pub always_allowed: bool,
    /// The tool asks again, but its grant is still on disk, because removing it
    /// failed. It can come back after a restart.
    pub is_revocation_unsaved: bool,
}

impl ShaleUiState {
    /// State of the MCP button in the composer, derived from the servers so that it is
    /// right after a restart and in every window.
    #[must_use]
    pub fn composer_mcp_status(&self) -> ComposerMcpStatus {
        let servers = self.mcp_servers.iter().map(|(config, _)| config);
        let enabled = servers.clone().filter(|config| config.enabled).count();
        if enabled > 0 {
            return ComposerMcpStatus::On { servers: enabled };
        }
        let paused = servers
            .filter(|config| self.mcp_paused_servers.contains(&config.id))
            .count();
        if paused > 0 {
            ComposerMcpStatus::Paused { servers: paused }
        } else {
            ComposerMcpStatus::NoneEnabled
        }
    }

    /// Counts the tools that a message sent now can use: those of enabled and connected MCP
    /// servers that the active preset allows.
    #[must_use]
    pub fn connected_mcp_tool_count(&self) -> usize {
        self.mcp_servers
            .iter()
            .filter(|(cfg, _)| {
                cfg.enabled
                    && self
                        .active_preset()
                        .is_none_or(|preset| preset.allows_mcp_server(&cfg.id))
            })
            .map(|(_, status)| match status {
                McpServerStatus::Connected { tool_count } => *tool_count,
                _ => 0,
            })
            .sum()
    }

    /// Display name of an MCP server, falling back to its id. The id is added
    /// when another server has the same name.
    #[must_use]
    pub fn mcp_server_name(&self, server_id: &str) -> String {
        let Some(name) = self
            .mcp_servers
            .iter()
            .find(|(cfg, _)| cfg.id == server_id)
            .map(|(cfg, _)| cfg.name.as_str())
            .filter(|name| !name.trim().is_empty())
        else {
            return server_id.to_owned();
        };
        let is_shared = self
            .mcp_servers
            .iter()
            .any(|(cfg, _)| cfg.id != server_id && cfg.name.trim() == name.trim());
        if is_shared {
            format!("{name} ({server_id})")
        } else {
            name.to_owned()
        }
    }

    /// Why prompt or resource lists of a server are missing or outdated, one line
    /// per list, or `None` when all of them loaded.
    #[must_use]
    pub fn mcp_list_failure(&self, server_id: &str) -> Option<String> {
        let reasons: Vec<String> = self
            .mcp_catalog
            .list_failures
            .iter()
            .filter(|failure| failure.server_id == server_id)
            .map(|failure| format!("Could not load {}: {}", failure.list, failure.error))
            .collect();
        (!reasons.is_empty()).then(|| reasons.join("\n"))
    }

    /// Removes a pending MCP request, returning its label if this window made it.
    pub(crate) fn take_mcp_request(&mut self, id: McpRequestId) -> Option<String> {
        let idx = self.pending_mcp_requests.iter().position(|p| p.id == id)?;
        Some(self.pending_mcp_requests.remove(idx).label)
    }

    /// Adds an MCP reply to the draft that Edit & Branch set aside, if that draft
    /// asked for it. Returns the label of the request.
    pub(crate) fn add_mcp_reply_to_stashed_draft(
        &mut self,
        id: McpRequestId,
        text: Option<&str>,
        attachments: &mut Vec<Attachment>,
    ) -> Option<String> {
        let draft = self.stashed_composer_draft.as_mut()?;
        let idx = draft.pending_mcp_requests.iter().position(|p| p.id == id)?;
        let label = draft.pending_mcp_requests.remove(idx).label;
        draft.attachments.append(attachments);
        if let Some(text) = text {
            let addition = text_below_draft(&draft.text, text);
            draft.text.push_str(&addition);
        }
        Some(label)
    }

    /// Lists the tools of one MCP server with their approval setting, by name.
    ///
    /// Includes tools with a grant that are not offered right now (the server is
    /// off or disconnected), so that every saved grant can be revoked.
    #[must_use]
    pub fn mcp_tool_permissions(&self, server_id: &str) -> Vec<McpToolPermission> {
        let mut tools: Vec<McpToolPermission> = self
            .mcp_tools
            .iter()
            .filter(|tool| tool.server_id == server_id)
            .map(|tool| {
                let key = tool.scoped_key();
                McpToolPermission {
                    name: tool.name.clone(),
                    title: tool.display_title().map(str::to_owned),
                    hints: tool
                        .annotations
                        .as_ref()
                        .map(McpToolAnnotations::hints)
                        .unwrap_or_default(),
                    definition: Some(tool.approval_binding()),
                    always_allowed: self.always_allow_tools.contains(&key),
                    is_revocation_unsaved: self.unsaved_always_allow_revocations.contains(&key),
                }
            })
            .collect();
        for key in self
            .always_allow_tools
            .iter()
            .chain(&self.unsaved_always_allow_revocations)
        {
            if let Some((granted_id, tool_name)) = parse_scoped_tool_key(key)
                && granted_id == server_id
                && !tools.iter().any(|tool| tool.name == tool_name)
            {
                tools.push(McpToolPermission {
                    name: tool_name.to_owned(),
                    title: None,
                    hints: Vec::new(),
                    definition: None,
                    always_allowed: self.always_allow_tools.contains(key),
                    is_revocation_unsaved: self.unsaved_always_allow_revocations.contains(key),
                });
            }
        }
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// Returns the name to show and announce for each MCP server, in list order.
    ///
    /// Servers have no path, so those that share a name are numbered, such as "Memory (2)".
    #[must_use]
    pub fn distinct_mcp_server_names(&self) -> Vec<String> {
        let items: Vec<_> = self
            .mcp_servers
            .iter()
            .map(|(config, _)| (config.name.as_str(), ""))
            .collect();
        distinct_names(&items)
    }

    /// Help text shown below MCP secret key/value rows in `Settings → MCP Servers`.
    ///
    /// While the keychain is unavailable, a secret saved there earlier cannot be
    /// read, but it still exists and a blank value keeps it.
    #[must_use]
    pub fn mcp_secrets_help(&self, form: McpSecretsForm) -> &'static str {
        match (self.secret_store_volatile, form) {
            (true, McpSecretsForm::Add) => {
                concat!(
                    "OS keychain is unavailable. Values are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::Edit) => {
                concat!(
                    "OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. A blank value keeps any secret already saved for that key, including one in the OS keychain that Shale cannot read right now. Removing a row cannot delete a secret from the OS keychain while it is unavailable. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::EditOtherTransport) => {
                concat!(
                    "Secrets saved for the previous transport are not carried over: enter each value again. OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. Switching the transport cannot delete a secret from the OS keychain while it is unavailable. ",
                    late_keychain_note!()
                )
            }
            (true, McpSecretsForm::EditOtherServer) => {
                concat!(
                    "Secrets saved for the previous server are not used for another one: enter each value again or remove its row. OS keychain is unavailable. Values you enter now are masked and kept in volatile memory for this session only (cleared on restart); never written to SQLite. ",
                    late_keychain_note!()
                )
            }
            (false, McpSecretsForm::EditOtherServer) => {
                "Secrets saved for the previous server are not used for another one: enter each value again or remove its row. Values are masked and stored in the OS keychain; never written to SQLite."
            }
            (false, McpSecretsForm::Add) => {
                "Values are masked and stored in the OS keychain; never written to SQLite."
            }
            (false, McpSecretsForm::Edit) => {
                "Values are masked and stored in the OS keychain; never written to SQLite. A blank value keeps any secret already saved for that key; remove a row to delete it."
            }
            (false, McpSecretsForm::EditOtherTransport) => {
                "Secrets saved for the previous transport are not carried over and are deleted when you save: enter each value again. Values are masked and stored in the OS keychain; never written to SQLite."
            }
        }
    }

    /// Placeholder text shown in MCP masked secret value inputs.
    #[must_use]
    pub fn mcp_secret_value_placeholder(&self, blank: McpBlankValue) -> &'static str {
        match (self.secret_store_volatile, blank) {
            (true, McpBlankValue::New) => "Secret value (masked, session only)",
            (false, McpBlankValue::New) => "Secret value (masked)",
            (true, McpBlankValue::KeepsSaved) => "Leave blank to keep saved secret",
            (false, McpBlankValue::KeepsSaved) => "Leave blank to keep existing secret",
            (_, McpBlankValue::NotCarriedOver) => "Enter this value again",
        }
    }

    /// Description text shown on the external MCP config import card in `Settings → MCP Servers`.
    #[must_use]
    pub fn mcp_import_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Import existing MCP server definitions in one click. OS keychain is unavailable — extracted API keys and env secrets are kept in volatile memory for this session only (cleared on restart). A key for a provider that Shale already has is not imported while the keychain is unavailable. ",
                late_keychain_note!()
            )
        } else {
            "Import existing MCP server definitions in one click. Extracted API keys and env secrets are isolated in the OS keychain."
        }
    }
}

/// What the MCP add/edit form does with the secrets it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpSecretsForm {
    /// Adds a new server.
    Add,
    /// Edits a server without changing between Stdio and HTTP.
    Edit,
    /// Edits a server and changes between Stdio and HTTP. Environment variables
    /// and headers are stored separately, so no saved value is kept.
    EditOtherTransport,
    /// Edits a server and changes its address, command or package. Saved values
    /// are not sent to another recipient, so they have to be entered again.
    EditOtherServer,
}

/// What saving a blank value in an MCP secret row means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpBlankValue {
    /// The row was added in this form, so there is nothing to keep.
    New,
    /// The secret already saved for that key is kept.
    KeepsSaved,
    /// The row came from a saved server, but its secret will not be kept, because
    /// the transport, the server or the name of the row was changed.
    NotCarriedOver,
}
