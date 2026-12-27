//! Multi-server MCP manager with an explicit tool-call approval gate.
//!
//! `tools/call` is only ever dispatched from [`McpManager::await_and_execute_if`],
//! after the exact [`ToolCallId`] has gone through `Pending → Approved` in the
//! [`ApprovalGate`].

mod approval;
mod connection;
mod sign_in;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use shale_core::mcp::{DEFAULT_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS};
use shale_core::{
    McpCatalog, McpCompletionRef, McpOAuthIndexStore, McpServerConfig, McpServerStatus,
    McpToolSpec, SecretStore,
};
use tokio::sync::watch;

use crate::approval::ApprovalGate;
use crate::client::{CallHealth, ClientOptions, McpClient};
use crate::context::{McpParts, McpPromptMessage, McpResourceContent, single_line_label};
use crate::elicitation::ElicitationBroker;
use crate::error::{McpError, McpResult};
use crate::oauth::{OAuthOptions, OAuthSession};

use connection::{MAX_FAILURE_TEXT_BYTES, scrub_server_secrets};

/// Longest per-call timeout honoured by [`McpManager::await_and_execute`].
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(MAX_MCP_TOOL_TIMEOUT_SECS);
/// Default per-call timeout.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(DEFAULT_MCP_TOOL_TIMEOUT_SECS);
/// Consecutive transport/protocol failures allowed before automatically
/// disconnecting an unhealthy MCP server. Failures to reach the server do not
/// count, so that it can be used again after an outage.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;

struct ServerEntry {
    config: McpServerConfig,
    /// Present for HTTP servers without a configured `Authorization` header.
    auth: Option<Arc<OAuthSession>>,
    client: Option<Arc<McpClient>>,
    /// Identifier of the in-flight [`McpManager::connect`] attempt, if any.
    /// Guards and completions only clear or mutate the entry when their id matches.
    connecting: Option<u64>,
    last_error: Option<String>,
    consecutive_failures: u32,
    /// The last connection used the legacy protocol, so the next one can skip
    /// the era probe. Cleared when the configuration changes.
    known_legacy: bool,
}

impl ServerEntry {
    fn live_client(&self) -> Option<&Arc<McpClient>> {
        self.client.as_ref().filter(|c| c.closed_reason().is_none())
    }

    fn status(&self) -> McpServerStatus {
        if self.connecting.is_some() {
            return McpServerStatus::Connecting;
        }
        if let Some(client) = &self.client {
            return match client.closed_reason().or_else(|| client.stopped_reason()) {
                Some(reason) => McpServerStatus::Error(scrub_server_secrets(&self.config, &reason)),
                None => McpServerStatus::Connected {
                    tool_count: client.tools().len(),
                },
            };
        }
        match &self.last_error {
            Some(err) => McpServerStatus::Error(scrub_server_secrets(&self.config, err)),
            None => McpServerStatus::Disconnected,
        }
    }
}

struct Inner {
    servers: Mutex<Vec<ServerEntry>>,
    next_connect_attempt: AtomicU64,
    gate: ApprovalGate,
    elicitations: ElicitationBroker,
    changes: watch::Sender<u64>,
    options: ClientOptions,
    /// Tools the host application runs itself. They share the approval gate
    /// with MCP tools but have no server connection.
    builtin_tools: Vec<McpToolSpec>,
    oauth: Option<OAuthContext>,
}

/// What every server needs to offer OAuth sign-in.
struct OAuthContext {
    secrets: Arc<dyn SecretStore>,
    index: Arc<dyn McpOAuthIndexStore>,
    options: OAuthOptions,
}

impl Inner {
    fn servers(&self) -> MutexGuard<'_, Vec<ServerEntry>> {
        self.servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn next_connect_attempt(&self) -> u64 {
        self.next_connect_attempt.fetch_add(1, Ordering::Relaxed)
    }

    fn bump(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    fn is_builtin_server(&self, server_id: &str) -> bool {
        self.builtin_tools.iter().any(|t| t.server_id == server_id)
    }
}

/// Owns every configured MCP server and the approval gate.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

impl fmt::Debug for McpManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary: Vec<(String, McpServerStatus, u32)> = self
            .inner
            .servers()
            .iter()
            .map(|s| (s.config.id.clone(), s.status(), s.consecutive_failures))
            .collect();
        f.debug_struct("McpManager")
            .field("servers", &summary)
            .field("gate", &self.inner.gate)
            .finish()
    }
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

impl McpManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(ClientOptions::default())
    }

    #[must_use]
    pub fn with_options(options: ClientOptions) -> Self {
        Self::build(options, Vec::new(), None)
    }

    /// Creates a manager whose approval gate also covers `builtin_tools`, which
    /// the caller executes through [`Self::await_and_execute_builtin`].
    ///
    /// Their server ids are reserved: an MCP server configured with one of them
    /// cannot connect, so it can never inherit a built-in tool's approvals.
    #[must_use]
    pub fn with_builtin_tools(builtin_tools: Vec<McpToolSpec>) -> Self {
        Self::build(ClientOptions::default(), builtin_tools, None)
    }

    /// Like [`Self::with_builtin_tools`], and remote servers can sign in with
    /// OAuth. Tokens are kept only in `secrets`, and `index` records which
    /// entries exist there.
    #[must_use]
    pub fn with_oauth(
        builtin_tools: Vec<McpToolSpec>,
        secrets: Arc<dyn SecretStore>,
        index: Arc<dyn McpOAuthIndexStore>,
        options: OAuthOptions,
    ) -> Self {
        Self::build(
            ClientOptions::default(),
            builtin_tools,
            Some(OAuthContext {
                secrets,
                index,
                options,
            }),
        )
    }

    fn build(
        options: ClientOptions,
        builtin_tools: Vec<McpToolSpec>,
        oauth: Option<OAuthContext>,
    ) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                servers: Mutex::new(Vec::new()),
                next_connect_attempt: AtomicU64::new(1),
                gate: ApprovalGate::new(),
                elicitations: ElicitationBroker::default(),
                changes,
                options,
                builtin_tools,
                oauth,
            }),
        }
    }

    /// Receiver bumped whenever statuses, tool lists, or approval policy may
    /// have changed.
    #[must_use]
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// The underlying gate (read-only inspection such as `pending()`).
    #[must_use]
    pub fn gate(&self) -> &ApprovalGate {
        &self.inner.gate
    }

    /// Server requests for user input that wait for an answer.
    #[must_use]
    pub fn elicitations(&self) -> &ElicitationBroker {
        &self.inner.elicitations
    }

    // ---- inspection --------------------------------------------------------

    /// Configured servers with their live status.
    ///
    /// Every returned [`McpServerConfig`] is passed through
    /// [`McpServerConfig::redacted_for_ui`] so plaintext env values, HTTP auth
    /// headers, and URL credentials/query/fragment tokens never escape into UI
    /// state or serializable events.
    #[must_use]
    pub fn servers(&self) -> Vec<(McpServerConfig, McpServerStatus)> {
        self.inner
            .servers()
            .iter()
            .map(|s| (s.config.redacted_for_ui(), s.status()))
            .collect()
    }

    /// The name of a server and why it cannot be started, if parts of it are missing.
    #[must_use]
    pub fn missing_parts_reason(&self, server_id: &str) -> Option<(String, String)> {
        let servers = self.inner.servers();
        // Not through `servers()`, which also replaces a query that is known.
        let config = &servers.iter().find(|s| s.config.id == server_id)?.config;
        Some((
            config.name.clone(),
            config.transport.missing_parts_reason()?,
        ))
    }

    /// Returns `true` if this server is registered with exactly this definition,
    /// credentials included. Lets callers skip a disruptive [`Self::upsert_server`]
    /// without reading credentials back out of the manager.
    #[must_use]
    pub fn has_exact_config(&self, config: &McpServerConfig) -> bool {
        self.inner.servers().iter().any(|s| s.config == *config)
    }

    /// Status of one server.
    #[must_use]
    pub fn status(&self, server_id: &str) -> Option<McpServerStatus> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map(ServerEntry::status)
    }

    /// Tools of every enabled, connected server.
    #[must_use]
    pub fn tools(&self) -> Vec<McpToolSpec> {
        self.inner
            .servers()
            .iter()
            .filter(|s| s.config.enabled)
            .filter_map(ServerEntry::live_client)
            .flat_map(|c| c.tools())
            .collect()
    }

    /// Prompts and resources of every enabled, connected server.
    #[must_use]
    pub fn catalog(&self) -> McpCatalog {
        let mut merged = McpCatalog::default();
        for entry in self.inner.servers().iter().filter(|s| s.config.enabled) {
            let Some(client) = entry.live_client() else {
                continue;
            };
            let mut catalog = client.catalog();
            for failure in &mut catalog.list_failures {
                // Scrub before shortening, so that no part of a secret is left.
                failure.error = single_line_label(
                    &scrub_server_secrets(&entry.config, &failure.error),
                    MAX_FAILURE_TEXT_BYTES,
                );
            }
            merged.list_failures.append(&mut catalog.list_failures);
            merged.prompts.extend(catalog.prompts);
            merged.resources.extend(catalog.resources);
            merged.resource_templates.extend(catalog.resource_templates);
            merged
                .completion_server_ids
                .extend(catalog.completion_server_ids);
        }
        merged
    }

    /// Configured display name of a server, falling back to its id.
    #[must_use]
    pub fn server_label(&self, server_id: &str) -> String {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map(|s| s.config.name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| server_id.to_owned())
    }

    /// Error text as one short line with the server's configured credentials
    /// removed, safe for UI state and events.
    #[must_use]
    pub fn describe_error(&self, server_id: &str, err: &McpError) -> String {
        let text = err.to_string();
        let scrubbed = self
            .inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or_else(|| text.clone(), |s| scrub_server_secrets(&s.config, &text));
        // Scrub before shortening, so that no part of a secret is left.
        single_line_label(&scrubbed, MAX_FAILURE_TEXT_BYTES)
    }

    /// Recent diagnostics (e.g. stderr tail) for a server.
    #[must_use]
    pub fn diagnostics(&self, server_id: &str) -> Vec<String> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(|s| s.client.as_ref().map(|c| c.diagnostics()))
            .unwrap_or_default()
    }

    /// Number of consecutive transport/protocol failures recorded for a server.
    #[must_use]
    pub fn consecutive_failures(&self, server_id: &str) -> u32 {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or(0, |s| s.consecutive_failures)
    }

    /// Re-fetches the tool list from a connected server and revokes any
    /// `Always allow` grants whose tool disappeared or whose definition
    /// ([`McpToolSpec::approval_binding`]) changed.
    pub async fn refresh_tools(&self, server_id: &str) -> McpResult<Vec<McpToolSpec>> {
        let client = self
            .inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(ServerEntry::live_client)
            .cloned()
            .ok_or_else(|| McpError::NotConnected(server_id.to_owned()))?;
        match client.refresh_tools().await {
            Ok(tools) => {
                self.inner.gate.reconcile_server_tools(server_id, &tools);
                self.record_health(server_id, CallHealth::Healthy).await;
                self.inner.bump();
                Ok(tools)
            }
            Err(err) => {
                self.record_health(server_id, CallHealth::of_error(&err))
                    .await;
                Err(err)
            }
        }
    }

    /// Expands a prompt the user picked.
    pub async fn get_prompt(
        &self,
        server_id: &str,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> McpResult<McpParts<McpPromptMessage>> {
        let client = self.enabled_client(server_id)?;
        let timeout = self.call_timeout_for_server(server_id);
        let result = client.get_prompt(name, arguments, timeout).await;
        self.record_result(server_id, &result).await;
        result
    }

    /// Reads a resource the user picked.
    pub async fn read_resource(
        &self,
        server_id: &str,
        uri: &str,
    ) -> McpResult<McpParts<McpResourceContent>> {
        let client = self.enabled_client(server_id)?;
        let timeout = self.call_timeout_for_server(server_id);
        let result = client.read_resource(uri, timeout).await;
        self.record_result(server_id, &result).await;
        result
    }

    /// Fetches suggestions for an argument the user is typing.
    ///
    /// Failures do not count against the server's health: suggestions are
    /// optional and requested as often as the user pauses typing.
    pub async fn complete_argument(
        &self,
        server_id: &str,
        reference: &McpCompletionRef,
        argument_name: &str,
        value: &str,
        context: &BTreeMap<String, String>,
    ) -> McpResult<Vec<String>> {
        self.enabled_client(server_id)?
            .complete_argument(reference, argument_name, value, context)
            .await
    }
}
