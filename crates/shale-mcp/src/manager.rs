//! Multi-server MCP manager with an explicit tool-call approval gate.
//!
//! `tools/call` is only ever dispatched from [`McpManager::await_and_execute`],
//! after the exact [`ToolCallId`] has gone through `Pending → Approved` in the
//! [`ApprovalGate`].

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use shale_core::{
    ConversationId, McpServerConfig, McpServerStatus, McpToolSpec, ToolCallId, ToolCallOutput,
    ToolCallRecord,
};
use tokio::sync::watch;

use crate::approval::{ApprovalError, ApprovalGate, Decision};
use crate::client::{CallHealth, ClientOptions, McpClient};
use crate::error::{McpError, McpResult};
use crate::output::error_output;

/// Longest per-call timeout honoured by [`McpManager::await_and_execute`].
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// Default per-call timeout.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Consecutive transport/protocol failures allowed before automatically
/// disconnecting an unhealthy MCP server.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;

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
                Some(reason) => McpServerStatus::Error(reason),
                None => McpServerStatus::Connected {
                    tool_count: client.tools().len(),
                },
            };
        }
        match &self.last_error {
            Some(err) => McpServerStatus::Error(err.clone()),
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
}

impl Drop for DiscardOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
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

    /// Receiver bumped whenever statuses or tool lists may have changed.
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

    /// Adds or replaces a server definition. A replaced server is disconnected.
    pub async fn upsert_server(&self, config: McpServerConfig) {
        let existed = self
            .inner
            .servers()
            .iter()
            .any(|s| s.config.id == config.id);
        if existed {
            self.disconnect(&config.id).await;
        }
        {
            let mut servers = self.inner.servers();
            if let Some(entry) = servers.iter_mut().find(|s| s.config.id == config.id) {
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

    /// Disconnects and forgets a server.
    pub async fn remove_server(&self, server_id: &str) {
        self.disconnect(server_id).await;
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

    /// Denies all pending approvals and disconnects every server.
    pub async fn shutdown(&self) {
        self.cancel_all_pending("shutting down");
        let ids: Vec<String> = self
            .inner
            .servers()
            .iter()
            .map(|s| s.config.id.clone())
            .collect();
        for id in ids {
            self.disconnect(&id).await;
        }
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
                if let Some(client) = weak_client.upgrade()
                    && let Some(reason) = client.closed_reason()
                {
                    inner
                        .gate
                        .cancel_where(&format!("server disconnected: {reason}"), |r| {
                            r.server_id == server_id
                        });
                }
                inner.bump();
            }
        });
    }

    // ---- inspection --------------------------------------------------------

    /// Configured servers with their live status.
    #[must_use]
    pub fn servers(&self) -> Vec<(McpServerConfig, McpServerStatus)> {
        self.inner
            .servers()
            .iter()
            .map(|s| (s.config.clone(), s.status()))
            .collect()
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

    /// Re-fetches the tool list from a connected server.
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

    // ---- approval gate -----------------------------------------------------

    fn callable_client(
        &self,
        server_id: &str,
        tool_name: &str,
    ) -> Result<Arc<McpClient>, ApprovalError> {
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
        if !client.has_tool(tool_name) {
            return Err(ApprovalError::UnknownTool {
                server: server_id.to_owned(),
                tool: tool_name.to_owned(),
            });
        }
        Ok(Arc::clone(client))
    }

    /// Registers a model-initiated call as `Pending`.
    ///
    /// The tool must exist on an enabled, connected server and the arguments
    /// must be a JSON object of at most 256 KiB and nesting depth 32. Nothing
    /// is sent to the server.
    pub fn request_approval(&self, record: ToolCallRecord) -> Result<ToolCallId, ApprovalError> {
        self.callable_client(&record.server_id, &record.tool_name)?;
        self.inner.gate.register(record)
    }

    /// Registers a model-initiated call as `Pending`, scoped to `conversation_id`
    /// so stopping generation in one conversation never cancels pending calls in another.
    pub fn request_approval_for_conversation(
        &self,
        conversation_id: ConversationId,
        record: ToolCallRecord,
    ) -> Result<ToolCallId, ApprovalError> {
        self.callable_client(&record.server_id, &record.tool_name)?;
        self.inner
            .gate
            .register_for_conversation(Some(conversation_id), record)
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
    /// * Approved → re-validates the approval under the gate's lock, runs
    ///   `tools/call` with `timeout` (clamped to 10 minutes) and returns the
    ///   completed record.
    ///
    /// Dropping the returned future discards the call.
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
        let record = gate.authorize_execution(tool_call_id)?;
        let timeout = timeout.clamp(Duration::from_millis(1), MAX_CALL_TIMEOUT);
        let output: ToolCallOutput =
            match self.callable_client(&record.server_id, &record.tool_name) {
                Ok(client) => {
                    let (out, health) = client
                        .call_tool_checked(&record.tool_name, record.arguments.clone(), timeout)
                        .await;
                    self.record_health(&record.server_id, health).await;
                    out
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
