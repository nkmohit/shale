//! Multi-server MCP manager with an explicit tool-call approval gate.
//!
//! `tools/call` is only ever dispatched from [`McpManager::await_and_execute`],
//! after the exact [`ToolCallId`] has gone through `Pending → Approved` in the
//! [`ApprovalGate`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use shale_core::mcp::{
    DEFAULT_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS,
    REDACTED_PLACEHOLDER, redact_url,
};
use shale_core::{
    ConversationId, McpCatalog, McpCompletionRef, McpServerConfig, McpServerStatus, McpToolSpec,
    McpTransport, ToolCallId, ToolCallOutput, ToolCallRecord,
};
use tokio::sync::watch;

use crate::approval::{ApprovalError, ApprovalGate, Decision, ToolAllowKey};
use crate::client::{CallHealth, ClientOptions, McpClient};
use crate::context::{McpParts, McpPromptMessage, McpResourceContent, single_line_label};
use crate::error::{McpError, McpResult};
use crate::output::error_output;

/// Longest per-call timeout honoured by [`McpManager::await_and_execute`].
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(MAX_MCP_TOOL_TIMEOUT_SECS);
/// Default per-call timeout.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(DEFAULT_MCP_TOOL_TIMEOUT_SECS);
/// Consecutive transport/protocol failures allowed before automatically
/// disconnecting an unhealthy MCP server.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Scrubs configured secret env values, HTTP header values, and URL query /
/// fragment / userinfo credentials from server error strings before they reach
/// UI state or events.
fn scrub_server_secrets(config: &McpServerConfig, text: &str) -> String {
    let mut out = text.to_owned();
    let scrub_token = |buf: &mut String, secret: &str| {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 {
            *buf = buf.replace(trimmed, REDACTED_PLACEHOLDER);
        }
    };
    let scrub_kv_segment = |buf: &mut String, segment: &str| {
        scrub_token(buf, segment);
        for pair in segment.split('&') {
            if let Some((_, val)) = pair.split_once('=') {
                scrub_token(buf, val);
            }
            scrub_token(buf, pair);
        }
    };
    match &config.transport {
        McpTransport::Stdio { env, .. } => {
            for value in env.values() {
                scrub_token(&mut out, value);
            }
        }
        McpTransport::Http { url, headers } => {
            let trimmed_url = url.trim();
            if !trimmed_url.is_empty() {
                let safe_url = redact_url(trimmed_url);
                if safe_url != trimmed_url {
                    out = out.replace(trimmed_url, &safe_url);
                }
                let before_frag = if let Some((before, frag)) = trimmed_url.split_once('#') {
                    scrub_kv_segment(&mut out, frag);
                    before
                } else {
                    trimmed_url
                };
                let before_query = if let Some((before, query)) = before_frag.split_once('?') {
                    scrub_kv_segment(&mut out, query);
                    before
                } else {
                    before_frag
                };
                let after_scheme = before_query
                    .find("://")
                    .filter(|&pos| !before_query[..pos].contains('/'))
                    .map(|pos| &before_query[pos + 3..])
                    .or_else(|| before_query.strip_prefix("//"))
                    .unwrap_or(before_query);
                let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
                if let Some(at_pos) = authority.rfind('@') {
                    let userinfo = &authority[..at_pos];
                    scrub_token(&mut out, userinfo);
                    if let Some((user, pass)) = userinfo.split_once(':') {
                        scrub_token(&mut out, user);
                        scrub_token(&mut out, pass);
                    }
                }
            }
            for value in headers.values() {
                let raw = value.trim();
                scrub_token(&mut out, raw);
                for prefix in ["Bearer ", "bearer ", "Basic ", "basic "] {
                    if let Some(token) = raw.strip_prefix(prefix) {
                        scrub_token(&mut out, token);
                    }
                }
            }
        }
    }
    out
}

/// Maximum byte length of a list failure shown in a server's status.
const MAX_FAILURE_TEXT_BYTES: usize = 300;

/// Whether a failed request means the connection itself is unhealthy.
fn health_for_error(err: &McpError) -> CallHealth {
    match err {
        // The server answered; it just rejected the request.
        McpError::Rpc { .. } => CallHealth::Healthy,
        McpError::Closed(_)
        | McpError::Unauthorized
        | McpError::UnsupportedVersion(_)
        | McpError::SessionExpired => CallHealth::FatalFailure(err.to_string()),
        _ => CallHealth::TransientFailure(err.to_string()),
    }
}

struct ServerEntry {
    config: McpServerConfig,
    client: Option<Arc<McpClient>>,
    connecting: bool,
    last_error: Option<String>,
    consecutive_failures: u32,
}

impl ServerEntry {
    fn live_client(&self) -> Option<&Arc<McpClient>> {
        self.client.as_ref().filter(|c| c.closed_reason().is_none())
    }

    fn status(&self) -> McpServerStatus {
        if self.connecting {
            return McpServerStatus::Connecting;
        }
        if let Some(client) = &self.client {
            return match client.closed_reason() {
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
    gate: ApprovalGate,
    changes: watch::Sender<u64>,
    options: ClientOptions,
}

impl Inner {
    fn servers(&self) -> MutexGuard<'_, Vec<ServerEntry>> {
        self.servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bump(&self) {
        self.changes.send_modify(|v| *v += 1);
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

struct DiscardOnDrop<'a> {
    gate: &'a ApprovalGate,
    id: ToolCallId,
    armed: bool,
    /// Set once `tools/call` is dispatched and left set until the guard is
    /// disarmed. A drop in that window, including while server health is
    /// recorded, must not look like a user denial.
    started: bool,
}

impl Drop for DiscardOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.started {
            self.gate.note_cancelled_after_start(self.id);
        } else {
            self.gate.discard(self.id);
        }
    }
}

impl McpManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(ClientOptions::default())
    }

    #[must_use]
    pub fn with_options(options: ClientOptions) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                servers: Mutex::new(Vec::new()),
                gate: ApprovalGate::new(),
                changes,
                options,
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

    // ---- server lifecycle -------------------------------------------------

    /// Adds or replaces a server definition. A replaced server is disconnected
    /// and any prior `Always allow` grants scoped to `config.id` are revoked.
    pub async fn upsert_server(&self, config: McpServerConfig) {
        let server_id = config.id.clone();
        let existed = self
            .inner
            .servers()
            .iter()
            .any(|s| s.config.id == server_id);
        if existed {
            self.disconnect(&server_id).await;
        }
        // Reconfiguring (or re-adding) a server always revokes prior Always allow
        // grants for that server_id so credentials, transport, or endpoint changes
        // cannot inherit old approvals.
        self.inner.gate.revoke_always_allow_for_server(&server_id);
        {
            let mut servers = self.inner.servers();
            if let Some(entry) = servers.iter_mut().find(|s| s.config.id == server_id) {
                entry.config = config;
                entry.last_error = None;
                entry.consecutive_failures = 0;
            } else {
                servers.push(ServerEntry {
                    config,
                    client: None,
                    connecting: false,
                    last_error: None,
                    consecutive_failures: 0,
                });
            }
        }
        self.inner.bump();
    }

    /// Disconnects and forgets a server, revoking its `Always allow` grants.
    pub async fn remove_server(&self, server_id: &str) {
        self.disconnect(server_id).await;
        self.inner.gate.revoke_always_allow_for_server(server_id);
        self.inner.servers().retain(|s| s.config.id != server_id);
        self.inner.bump();
    }

    /// Enables or disables a server. Disabling disconnects it and denies its
    /// pending tool calls; enabling does not connect (call [`Self::connect`]).
    pub async fn set_enabled(&self, server_id: &str, enabled: bool) -> McpResult<()> {
        {
            let mut servers = self.inner.servers();
            let entry = servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .ok_or_else(|| McpError::NotConnected(format!("unknown server `{server_id}`")))?;
            entry.config.enabled = enabled;
        }
        if !enabled {
            self.disconnect(server_id).await;
        }
        self.inner.bump();
        Ok(())
    }

    /// Connects an enabled server: handshake plus tool discovery.
    pub async fn connect(&self, server_id: &str) -> McpResult<()> {
        let (config, previous) = {
            let mut servers = self.inner.servers();
            let entry = servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .ok_or_else(|| McpError::NotConnected(format!("unknown server `{server_id}`")))?;
            if !entry.config.enabled {
                return Err(McpError::InvalidConfig(format!(
                    "server `{server_id}` is disabled"
                )));
            }
            if entry.connecting {
                return Err(McpError::Protocol(
                    "a connection attempt is in progress".into(),
                ));
            }
            entry.connecting = true;
            entry.last_error = None;
            (entry.config.clone(), entry.client.take())
        };
        self.inner.bump();
        if let Some(previous) = previous {
            previous.close().await;
        }
        let result = McpClient::connect(&config, self.inner.options).await;
        let outcome = {
            let mut servers = self.inner.servers();
            match servers.iter_mut().find(|s| s.config.id == server_id) {
                None => result.map(|client| Some((client, false))),
                Some(entry) => {
                    entry.connecting = false;
                    match result {
                        Ok(client) if entry.config.enabled && entry.config == config => {
                            entry.client = Some(Arc::clone(&client));
                            entry.consecutive_failures = 0;
                            Ok(Some((client, true)))
                        }
                        Ok(client) => Ok(Some((client, false))),
                        Err(err) => {
                            entry.consecutive_failures =
                                entry.consecutive_failures.saturating_add(1);
                            entry.last_error = Some(err.to_string());
                            Err(err)
                        }
                    }
                }
            }
        };
        if let Ok(Some((ref client, true))) = outcome {
            self.inner
                .gate
                .reconcile_server_tools(server_id, &client.tools());
        }
        self.inner.bump();
        match outcome {
            Ok(Some((client, true))) => {
                self.forward_changes(server_id.to_owned(), &client);
                Ok(())
            }
            Ok(Some((client, false))) => {
                client.close().await;
                Err(McpError::Closed("server changed while connecting".into()))
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Connects every enabled server concurrently; returns per-server errors.
    pub async fn connect_all_enabled(&self) -> Vec<(String, McpError)> {
        let ids: Vec<String> = self
            .inner
            .servers()
            .iter()
            .filter(|s| s.config.enabled)
            .map(|s| s.config.id.clone())
            .collect();
        let results = futures::future::join_all(ids.iter().map(|id| self.connect(id))).await;
        ids.into_iter()
            .zip(results)
            .filter_map(|(id, r)| r.err().map(|e| (id, e)))
            .collect()
    }

    /// Disconnects a server and denies its pending tool calls.
    pub async fn disconnect(&self, server_id: &str) {
        let client = {
            let mut servers = self.inner.servers();
            servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .and_then(|entry| {
                    entry.last_error = None;
                    entry.client.take()
                })
        };
        self.inner
            .gate
            .cancel_where("server disconnected", |r| r.server_id == server_id);
        if let Some(client) = client {
            client.close().await;
        }
        self.inner.bump();
    }

    /// Denies all pending approvals, drops untaken cancelled-after-start
    /// records, and disconnects every server.
    pub async fn shutdown(&self) {
        self.cancel_all_pending("shutting down");
        self.inner.gate.clear_cancelled_after_start();
        let ids: Vec<String> = self
            .inner
            .servers()
            .iter()
            .map(|s| s.config.id.clone())
            .collect();
        futures::future::join_all(ids.iter().map(|id| self.disconnect(id))).await;
    }

    fn forward_changes(&self, server_id: String, client: &Arc<McpClient>) {
        let mut rx = client.subscribe();
        if let Some(reason) = client.closed_reason() {
            self.inner
                .gate
                .cancel_where(&format!("server disconnected: {reason}"), |r| {
                    r.server_id == server_id
                });
            self.inner.bump();
            return;
        }
        let inner = Arc::downgrade(&self.inner);
        let weak_client = Arc::downgrade(client);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(inner) = inner.upgrade() else { break };
                if let Some(client) = weak_client.upgrade() {
                    if let Some(reason) = client.closed_reason() {
                        inner
                            .gate
                            .cancel_where(&format!("server disconnected: {reason}"), |r| {
                                r.server_id == server_id
                            });
                    } else {
                        inner
                            .gate
                            .reconcile_server_tools(&server_id, &client.tools());
                    }
                }
                inner.bump();
            }
        });
        // The background prompt and resource listing may have finished before
        // `rx` existed, in which case nothing above would announce it.
        if client.catalog() != McpCatalog::default() {
            self.inner.bump();
        }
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

    async fn record_health(&self, server_id: &str, health: CallHealth) {
        let to_close: Option<Arc<McpClient>> = {
            let mut servers = self.inner.servers();
            let Some(entry) = servers.iter_mut().find(|s| s.config.id == server_id) else {
                return;
            };
            match health {
                CallHealth::Healthy => {
                    entry.consecutive_failures = 0;
                    None
                }
                CallHealth::FatalFailure(reason) => {
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    entry.last_error = Some(reason);
                    entry.client.take()
                }
                CallHealth::TransientFailure(reason) => {
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    if entry.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        entry.last_error = Some(format!(
                            "disconnected after {} consecutive failures (last: {reason})",
                            entry.consecutive_failures
                        ));
                        entry.client.take()
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(client) = to_close {
            self.inner
                .gate
                .cancel_where("server disconnected after fatal error", |r| {
                    r.server_id == server_id
                });
            client.close().await;
            self.inner.bump();
        }
    }

    /// Re-fetches the tool list from a connected server and revokes any
    /// `Always allow` grants whose tool disappeared or whose `input_schema`
    /// changed.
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
                let health = match &err {
                    McpError::Closed(_)
                    | McpError::Unauthorized
                    | McpError::UnsupportedVersion(_)
                    | McpError::SessionExpired => CallHealth::FatalFailure(err.to_string()),
                    _ => CallHealth::TransientFailure(err.to_string()),
                };
                self.record_health(server_id, health).await;
                Err(err)
            }
        }
    }

    // ---- prompts and resources ---------------------------------------------
    //
    // These are only sent for an explicit user action in the composer, never for
    // a model request, so they do not go through the tool approval gate.

    fn enabled_client(&self, server_id: &str) -> McpResult<Arc<McpClient>> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id && s.config.enabled)
            .and_then(ServerEntry::live_client)
            .cloned()
            .ok_or_else(|| McpError::NotConnected(server_id.to_owned()))
    }

    async fn record_result<T>(&self, server_id: &str, result: &McpResult<T>) {
        let health = result
            .as_ref()
            .map_or_else(health_for_error, |_| CallHealth::Healthy);
        self.record_health(server_id, health).await;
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

    // ---- server-scoped always-allow policy --------------------------------

    /// Grants or revokes `Always allow` strictly for `(server_id, tool_name)`.
    ///
    /// When enabling (`allowed = true`), the server must be enabled and
    /// connected and must currently expose `tool_name`; the grant is bound to
    /// the tool's live `input_schema` and is automatically invalidated if the
    /// server is reconfigured, removed, or changes the tool's schema.
    pub fn set_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        allowed: bool,
    ) -> Result<(), ApprovalError> {
        if !allowed {
            if self.inner.gate.revoke_tool_always(server_id, tool_name) {
                self.inner.bump();
            }
            return Ok(());
        }
        let (_, tool_spec) = self.callable_tool(server_id, tool_name)?;
        self.inner
            .gate
            .allow_tool_always(server_id, tool_name, Some(tool_spec.input_schema));
        self.inner.bump();
        Ok(())
    }

    /// Transitions `tool_call_id` from `Pending → Approved` and grants
    /// server-scoped, schema-bound `Always allow` for that call's
    /// `(server_id, tool_name)`.
    pub fn approve_and_always_allow(
        &self,
        tool_call_id: ToolCallId,
    ) -> Result<ToolCallRecord, ApprovalError> {
        let pending = self
            .inner
            .gate
            .get(tool_call_id)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        let (_, tool_spec) = self.callable_tool(&pending.server_id, &pending.tool_name)?;
        let approved = self.inner.gate.approve(tool_call_id)?;
        self.inner.gate.allow_tool_always(
            &approved.server_id,
            &approved.tool_name,
            Some(tool_spec.input_schema),
        );
        self.inner.bump();
        Ok(approved)
    }

    /// Revokes `Always allow` for `(server_id, tool_name)`.
    pub fn revoke_always_allow(&self, server_id: &str, tool_name: &str) -> bool {
        let removed = self.inner.gate.revoke_tool_always(server_id, tool_name);
        if removed {
            self.inner.bump();
        }
        removed
    }

    /// Revokes all `Always allow` grants belonging to `server_id`.
    pub fn revoke_always_allow_for_server(&self, server_id: &str) -> usize {
        let removed = self.inner.gate.revoke_always_allow_for_server(server_id);
        if removed > 0 {
            self.inner.bump();
        }
        removed
    }

    /// Returns whether `(server_id, tool_name)` currently has a valid
    /// `Always allow` grant matching the connected server's live tool schema.
    #[must_use]
    pub fn is_always_allowed(&self, server_id: &str, tool_name: &str) -> bool {
        let Ok((_, tool_spec)) = self.callable_tool(server_id, tool_name) else {
            return false;
        };
        self.inner
            .gate
            .is_always_allowed(server_id, tool_name, Some(&tool_spec.input_schema))
    }

    /// Lists all active `(server_id, tool_name)` `Always allow` grants.
    #[must_use]
    pub fn always_allowed_tools(&self) -> Vec<ToolAllowKey> {
        self.inner.gate.always_allowed_tools()
    }

    /// Lists all active `Always allow` grants in canonical
    /// `"{server_id}::{tool_name}"` format.
    #[must_use]
    pub fn always_allowed_canonical_keys(&self) -> Vec<String> {
        self.inner.gate.always_allowed_canonical_keys()
    }

    /// Returns the effective per-call tool timeout configured for `server_id`,
    /// falling back to [`DEFAULT_CALL_TIMEOUT`] when the server is unknown or
    /// has no custom override.
    #[must_use]
    pub fn call_timeout_for_server(&self, server_id: &str) -> Duration {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or(DEFAULT_CALL_TIMEOUT, |s| {
                Duration::from_secs(s.config.effective_tool_timeout_secs())
            })
    }

    // ---- approval gate -----------------------------------------------------

    fn callable_tool(
        &self,
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Arc<McpClient>, McpToolSpec), ApprovalError> {
        let (client, spec, _) = self.callable_tool_with_timeout(server_id, tool_name)?;
        Ok((client, spec))
    }

    fn callable_tool_with_timeout(
        &self,
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Arc<McpClient>, McpToolSpec, Option<Duration>), ApprovalError> {
        let (client, server_timeout) = {
            let servers = self.inner.servers();
            let entry = servers
                .iter()
                .find(|s| s.config.id == server_id)
                .ok_or_else(|| ApprovalError::UnknownServer(server_id.to_owned()))?;
            if !entry.config.enabled {
                return Err(ApprovalError::ServerDisabled(server_id.to_owned()));
            }
            let client = entry
                .live_client()
                .ok_or_else(|| ApprovalError::ServerNotConnected(server_id.to_owned()))?;
            let server_timeout = entry.config.tool_timeout_secs.map(|secs| {
                Duration::from_secs(
                    secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS),
                )
            });
            (Arc::clone(client), server_timeout)
        };
        let spec = client
            .tools()
            .into_iter()
            .find(|t| t.name == tool_name)
            .ok_or_else(|| ApprovalError::UnknownTool {
                server: server_id.to_owned(),
                tool: tool_name.to_owned(),
            })?;
        Ok((client, spec, server_timeout))
    }

    /// Registers a model-initiated call as `Pending` (or immediately `Approved`
    /// if a matching server-scoped, schema-bound `Always allow` grant exists).
    ///
    /// The tool must exist on an enabled, connected server and the arguments
    /// must be a JSON object of at most 256 KiB and nesting depth 32. Nothing
    /// is sent to the server.
    pub fn request_approval(&self, record: ToolCallRecord) -> Result<ToolCallId, ApprovalError> {
        let (_, tool_spec) = self.callable_tool(&record.server_id, &record.tool_name)?;
        let outcome =
            self.inner
                .gate
                .register_with_policy(None, record, Some(&tool_spec.input_schema))?;
        if outcome.revoked_stale_allow {
            self.inner.bump();
        }
        Ok(outcome.id)
    }

    /// Registers a model-initiated call as `Pending` (or immediately `Approved`
    /// if a matching server-scoped, schema-bound `Always allow` grant exists),
    /// scoped to `conversation_id` so stopping generation in one conversation
    /// never cancels pending calls in another.
    pub fn request_approval_for_conversation(
        &self,
        conversation_id: ConversationId,
        record: ToolCallRecord,
    ) -> Result<ToolCallId, ApprovalError> {
        let (_, tool_spec) = self.callable_tool(&record.server_id, &record.tool_name)?;
        let outcome = self.inner.gate.register_with_policy(
            Some(conversation_id),
            record,
            Some(&tool_spec.input_schema),
        )?;
        if outcome.revoked_stale_allow {
            self.inner.bump();
        }
        Ok(outcome.id)
    }

    /// `Pending → Approved`. Rejects unknown or already-decided ids.
    pub fn approve(&self, tool_call_id: ToolCallId) -> Result<ToolCallRecord, ApprovalError> {
        self.inner.gate.approve(tool_call_id)
    }

    /// `Pending → Denied { reason }`. Rejects unknown or already-decided ids.
    pub fn deny(
        &self,
        tool_call_id: ToolCallId,
        reason: impl Into<String>,
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.inner.gate.deny(tool_call_id, reason)
    }

    /// Denies every still-pending call (e.g. application shutdown).
    pub fn cancel_all_pending(&self, reason: &str) -> usize {
        self.inner.gate.cancel_all_pending(reason)
    }

    /// Takes the audit record for a `tools/call` that was dropped after it
    /// started. `None` when the call was still waiting for approval.
    ///
    /// The record is [`shale_core::ToolApprovalState::Cancelled`], not
    /// `Denied`, and its output is
    /// [`shale_core::CANCELLED_AFTER_START_MESSAGE`].
    #[must_use]
    pub fn take_cancelled_after_start(&self, tool_call_id: ToolCallId) -> Option<ToolCallRecord> {
        self.inner.gate.take_cancelled_after_start(tool_call_id)
    }

    /// Removes a call that [`Self::await_and_execute`] has not started.
    ///
    /// Stop can win after an auto-approved call is registered and before that
    /// future is polled. [`Self::deny`] rejects an already-approved id, so the
    /// entry is removed here and never dispatched.
    pub fn discard_unstarted(&self, tool_call_id: ToolCallId) {
        self.inner.gate.discard_if_not_started(tool_call_id);
    }

    /// Denies every still-pending call scoped to `conversation_id`, leaving
    /// pending calls in all other conversations untouched.
    pub fn cancel_pending_for_conversation(
        &self,
        conversation_id: ConversationId,
        reason: &str,
    ) -> usize {
        self.inner
            .gate
            .cancel_pending_for_conversation(conversation_id, reason)
    }

    /// Waits for the user's decision on `tool_call_id` and acts on it.
    ///
    /// * Denied → returns the record with the `"User denied this tool call"`
    ///   error output; the server is never contacted.
    /// * Approved → re-validates the approval under the gate's lock, verifies
    ///   any auto-approved tool schema has not changed, runs `tools/call` with
    ///   the server's configured `tool_timeout_secs` (falling back to `timeout`,
    ///   clamped to 10 minutes), and returns the completed record.
    ///
    /// Dropping the future before `tools/call` is sent discards the call.
    /// Dropping it after dispatch sends `notifications/cancelled` with reason
    /// `"user cancelled"` and stores a cancelled-after-start record for
    /// [`Self::take_cancelled_after_start`]. That record is not `Denied`.
    pub async fn await_and_execute(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
    ) -> Result<ToolCallRecord, ApprovalError> {
        let gate = &self.inner.gate;
        let receiver = gate.take_receiver(tool_call_id)?;
        let mut guard = DiscardOnDrop {
            gate,
            id: tool_call_id,
            armed: true,
            started: false,
        };
        match receiver.await {
            Ok(Decision::Approved) => {}
            Ok(Decision::Denied(_)) | Err(_) => {
                let record = gate
                    .finish_denied(tool_call_id, "cancelled")
                    .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
                guard.armed = false;
                return Ok(record);
            }
        }
        // Authorization is re-checked under the lock right before dispatch.
        let (record, auto_approved_schema) = gate.authorize_execution_with_schema(tool_call_id)?;
        let output: ToolCallOutput = match self
            .callable_tool_with_timeout(&record.server_id, &record.tool_name)
        {
            Ok((client, tool_spec, server_timeout)) => {
                if let Some(expected_schema) = auto_approved_schema
                    && tool_spec.input_schema != expected_schema
                {
                    gate.revoke_tool_always(&record.server_id, &record.tool_name);
                    self.inner.bump();
                    error_output("tool call aborted: tool input schema changed after auto-approval")
                } else {
                    let effective_timeout = server_timeout
                        .unwrap_or(timeout)
                        .clamp(Duration::from_millis(1), MAX_CALL_TIMEOUT);
                    guard.started = true;
                    let (out, health) = client
                        .call_tool_checked(
                            &record.tool_name,
                            record.arguments.clone(),
                            effective_timeout,
                        )
                        .await;
                    // Leave `started` set across `record_health`. A fatal call
                    // awaits `client.close()`, and dropping there must stay
                    // Cancelled rather than fall through to a denial.
                    self.record_health(&record.server_id, health).await;
                    out
                }
            }
            Err(err) => error_output(format!("tool call failed: {err}")),
        };
        let finished = gate
            .finish(tool_call_id, output)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        guard.armed = false;
        Ok(finished)
    }
}
