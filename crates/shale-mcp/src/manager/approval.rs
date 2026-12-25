//! Permissions for tools, and calls that wait for the decision of the user.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use shale_core::mcp::{MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS};
use shale_core::{
    ConversationId, McpToolSpec, TextOrigin, ToolApprovalState, ToolCallId, ToolCallOutput,
    ToolCallRecord,
};

use crate::approval::{ApprovalError, ApprovalGate, Decision, ToolAllowKey};
use crate::client::{CallContext, McpClient};
use crate::output::error_output;

use super::{DEFAULT_CALL_TIMEOUT, MAX_CALL_TIMEOUT, McpManager, ServerEntry};

/// Finds a tool that can be called now, with the server entry and live client
/// that offer it.
fn callable_tool_in<'a>(
    servers: &'a [ServerEntry],
    server_id: &str,
    tool_name: &str,
) -> Result<(&'a ServerEntry, &'a Arc<McpClient>, McpToolSpec), ApprovalError> {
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
    let spec = client
        .tools()
        .into_iter()
        .find(|t| t.name == tool_name)
        .ok_or_else(|| ApprovalError::UnknownTool {
            server: server_id.to_owned(),
            tool: tool_name.to_owned(),
        })?;
    Ok((entry, client, spec))
}

struct DiscardOnDrop<'a> {
    pub(super) gate: &'a ApprovalGate,
    pub(super) id: ToolCallId,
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

/// Outcome of waiting for the user's decision on one tool call.
enum DecidedCall<'a, 'b> {
    /// Finalized as denied; nothing may run.
    Denied(Box<ToolCallRecord>),
    /// Cleared to run once. Dropping `guard` cleans up an unfinished call.
    Authorized {
        guard: DiscardOnDrop<'a>,
        record: Box<ToolCallRecord>,
        /// Schema the `Always allow` grant was bound to, if it was auto-approved.
        auto_approved_schema: Option<Value>,
        /// Execution slot acquired after approval and held until execution ends.
        _slot: Option<tokio::sync::SemaphorePermit<'b>>,
    },
}

impl McpManager {
    // ---- server-scoped always-allow policy --------------------------------

    /// Grants or revokes `Always allow` strictly for `(server_id, tool_name)`.
    ///
    /// When enabling (`allowed = true`), the server must be enabled and
    /// connected and must currently expose `tool_name`; the grant is bound to
    /// the tool's live [`McpToolSpec::approval_binding`] and is automatically
    /// invalidated if the server is reconfigured, removed, or changes the
    /// tool's schemas, title or annotations.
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
        let definition = self.live_tool_schema(server_id, tool_name)?;
        self.grant_always_allow(server_id, tool_name, &definition)
            .map(|_| ())
    }

    /// Records a new user decision to always allow `(server_id, tool_name)` and
    /// returns the [`McpToolSpec::saved_grant_binding`] of exactly the tool and
    /// server it was given for, so the caller can persist a fingerprint of it.
    ///
    /// `shown_definition` is the [`McpToolSpec::approval_binding`] the user
    /// decided on. If the live tool differs, nothing is granted and
    /// [`ApprovalError::DefinitionChanged`] is returned.
    pub fn grant_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        shown_definition: &Value,
    ) -> Result<Value, ApprovalError> {
        let binding = {
            // Held until the grant is recorded. A server edit then either makes
            // this fail or revokes the grant, and never leaves it active for the
            // new definition.
            let servers = self.inner.servers();
            let (definition, binding) = self.grant_bindings_in(&servers, server_id, tool_name)?;
            if definition != *shown_definition {
                return Err(ApprovalError::DefinitionChanged {
                    server: server_id.to_owned(),
                    tool: tool_name.to_owned(),
                });
            }
            self.inner
                .gate
                .allow_tool_always(server_id, tool_name, Some(definition));
            binding
        };
        self.inner.bump();
        Ok(binding)
    }

    /// Re-applies a grant saved earlier, only if `is_approved` accepts the
    /// current [`McpToolSpec::saved_grant_binding`] of the tool.
    ///
    /// The definition that is checked is the one the grant is bound to, so
    /// neither the tool nor its server can change in between. Returns
    /// `Ok(false)` when the saved grant is stale: the binding was rejected, the
    /// connected server no longer has the tool, or the grant was already revoked
    /// by drift. Any active grant is then revoked, and only
    /// [`Self::grant_always_allow`] can bring it back. Returns `Err` when the
    /// server is not available, so nothing could be checked.
    pub fn restore_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        is_approved: impl FnOnce(&Value) -> bool,
    ) -> Result<bool, ApprovalError> {
        let Some(key) = ToolAllowKey::new(server_id, tool_name) else {
            return Ok(false);
        };
        let (is_current, changed) = {
            // Held for the same reason as in `grant_always_allow`.
            let servers = self.inner.servers();
            let approved_binding = match self.grant_bindings_in(&servers, server_id, tool_name) {
                Ok((schema, binding)) => is_approved(&binding).then_some(schema),
                Err(ApprovalError::UnknownTool { .. }) => None,
                Err(err) => return Err(err),
            };
            match approved_binding {
                Some(binding) => {
                    let restored = self.inner.gate.restore_tool_always(key, binding);
                    (restored.is_some(), restored == Some(true))
                }
                None => (false, self.inner.gate.revoke_tool_for_drift(key)),
            }
        };
        if changed {
            self.inner.bump();
        }
        Ok(is_current)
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
        let schema = self.live_tool_schema(&pending.server_id, &pending.tool_name)?;
        let approved = self.inner.gate.approve(tool_call_id)?;
        self.inner
            .gate
            .allow_tool_always(&approved.server_id, &approved.tool_name, Some(schema));
        self.inner.bump();
        Ok(approved)
    }

    /// Transitions `tool_call_id` from `Pending → Approved` after verifying that
    /// its live tool matches `shown_definition`, and records a server-scoped,
    /// schema-bound `Always allow` grant when `should_grant(server_id, tool_name)`
    /// returns `true`.
    ///
    /// Holds the server list lock across verification, approval, and grant,
    /// matching [`Self::grant_always_allow`]. If the call is not `Pending` or
    /// the live tool differs from `shown_definition`, nothing is approved or
    /// granted. Returns `(approved_record, granted_in_memory)`.
    pub fn approve_and_grant_always_allow_if(
        &self,
        tool_call_id: ToolCallId,
        shown_definition: &Value,
        should_grant: impl FnOnce(&str, &str) -> bool,
    ) -> Result<(ToolCallRecord, bool), ApprovalError> {
        let (approved, granted) = {
            let servers = self.inner.servers();
            let pending = self
                .inner
                .gate
                .get(tool_call_id)
                .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
            if pending.approval != ToolApprovalState::Pending {
                return Err(ApprovalError::AlreadyDecided(tool_call_id));
            }
            let (definition, _binding) =
                self.grant_bindings_in(&servers, &pending.server_id, &pending.tool_name)?;
            if definition != *shown_definition {
                return Err(ApprovalError::DefinitionChanged {
                    server: pending.server_id,
                    tool: pending.tool_name,
                });
            }
            let approved = self.inner.gate.approve(tool_call_id)?;
            let granted = should_grant(&approved.server_id, &approved.tool_name);
            if granted {
                self.inner.gate.allow_tool_always(
                    &approved.server_id,
                    &approved.tool_name,
                    Some(definition),
                );
            }
            (approved, granted)
        };
        if granted {
            self.inner.bump();
        }
        Ok((approved, granted))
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
        let Ok(schema) = self.live_tool_schema(server_id, tool_name) else {
            return false;
        };
        self.inner
            .gate
            .is_always_allowed(server_id, tool_name, Some(&schema))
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

    /// Current [`McpToolSpec::approval_binding`] of a built-in tool or of a tool on an enabled,
    /// connected server.
    fn live_tool_schema(&self, server_id: &str, tool_name: &str) -> Result<Value, ApprovalError> {
        self.live_tool(server_id, tool_name)
            .map(|spec| spec.approval_binding())
    }

    /// A built-in tool or a tool on an enabled, connected server.
    fn live_tool(&self, server_id: &str, tool_name: &str) -> Result<McpToolSpec, ApprovalError> {
        if self.inner.is_builtin_server(server_id) {
            return self
                .inner
                .builtin_tools
                .iter()
                .find(|t| t.server_id == server_id && t.name == tool_name)
                .cloned()
                .ok_or_else(|| ApprovalError::UnknownTool {
                    server: server_id.to_owned(),
                    tool: tool_name.to_owned(),
                });
        }
        let (_, spec, _) = self.callable_tool_with_timeout(server_id, tool_name)?;
        Ok(spec)
    }

    /// What an active and a saved `Always allow` grant for a tool are bound to.
    ///
    /// A built-in tool has no transport, so its saved binding holds only the
    /// tool and can never equal that of a tool on an MCP server.
    fn grant_bindings_in(
        &self,
        servers: &[ServerEntry],
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Value, Value), ApprovalError> {
        if self.inner.is_builtin_server(server_id) {
            let schema = self.live_tool_schema(server_id, tool_name)?;
            let binding = serde_json::json!({ "tool": schema });
            return Ok((schema, binding));
        }
        let (entry, _, spec) = callable_tool_in(servers, server_id, tool_name)?;
        let binding = spec.saved_grant_binding(&entry.config.transport);
        Ok((spec.approval_binding(), binding))
    }

    fn callable_tool_with_timeout(
        &self,
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Arc<McpClient>, McpToolSpec, Option<Duration>), ApprovalError> {
        let servers = self.inner.servers();
        let (entry, client, spec) = callable_tool_in(&servers, server_id, tool_name)?;
        let server_timeout = entry.config.tool_timeout_secs.map(|secs| {
            Duration::from_secs(secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS))
        });
        Ok((Arc::clone(client), spec, server_timeout))
    }

    /// Registers a model-initiated call as `Pending` (or immediately `Approved`
    /// if a matching server-scoped, schema-bound `Always allow` grant exists).
    ///
    /// The tool must exist on an enabled, connected server and the arguments
    /// must be a JSON object of at most 256 KiB and nesting depth 32. Nothing
    /// is sent to the server.
    pub fn request_approval(&self, record: ToolCallRecord) -> Result<ToolCallId, ApprovalError> {
        let schema = self.live_tool_schema(&record.server_id, &record.tool_name)?;
        let outcome = self
            .inner
            .gate
            .register_with_policy(None, record, Some(&schema), &[])?;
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
        self.request_approval_beside_outside_text(conversation_id, record, &[])
    }

    /// Like [`Self::request_approval_for_conversation`], for a request to the model
    /// that held text of `outside_origins`.
    ///
    /// Such text may have caused the call. If there is any, an `Always allow` grant
    /// does not approve the call, except as
    /// [`McpToolSpec::keeps_grant_beside_outside_text`] says. The grant itself stays,
    /// and [`ToolCallRecord::grant_suspended_by`] of the pending call says why the
    /// user is asked.
    pub fn request_approval_beside_outside_text(
        &self,
        conversation_id: ConversationId,
        record: ToolCallRecord,
        outside_origins: &[TextOrigin],
    ) -> Result<ToolCallId, ApprovalError> {
        // One spec for both, so the hints that keep the grant active are the ones that
        // it is checked against. The built-in web tools have no hints: they send a query
        // or an address out.
        let spec = self.live_tool(&record.server_id, &record.tool_name)?;
        let schema = spec.approval_binding();
        let suspended_by: &[TextOrigin] = if spec.keeps_grant_beside_outside_text() {
            &[]
        } else {
            outside_origins
        };
        let outcome = self.inner.gate.register_with_policy(
            Some(conversation_id),
            record,
            Some(&schema),
            suspended_by,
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

    /// Waits for the user's decision and, when approved, acquires an optional
    /// execution slot, runs `permit`, and then re-checks the authorization under
    /// the gate's lock right before dispatch.
    async fn await_decision<'a, 'b>(
        &'a self,
        tool_call_id: ToolCallId,
        permit: impl Future<Output = Result<(), String>>,
        concurrency: Option<&'b tokio::sync::Semaphore>,
    ) -> Result<DecidedCall<'a, 'b>, ApprovalError> {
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
                return Ok(DecidedCall::Denied(Box::new(record)));
            }
        }
        // Acquire the execution slot only after approval so pending calls never
        // occupy slots while waiting on the user. If dropped while waiting here,
        // `guard.started` is still false and the call is discarded unstarted.
        let slot = match concurrency {
            Some(sem) => match sem.acquire().await {
                Ok(permit_guard) => Some(permit_guard),
                Err(_) => {
                    let record = gate
                        .finish_refused(tool_call_id, "tool execution limit closed")
                        .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
                    guard.armed = false;
                    return Ok(DecidedCall::Denied(Box::new(record)));
                }
            },
            None => None,
        };
        if let Err(reason) = permit.await {
            let record = gate
                .finish_refused(tool_call_id, &reason)
                .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
            guard.armed = false;
            return Ok(DecidedCall::Denied(Box::new(record)));
        }
        let (record, auto_approved_schema) =
            match gate.authorize_execution_with_schema(tool_call_id) {
                Ok(authorized) => authorized,
                Err(withdrawn @ ApprovalError::GrantWithdrawn(_)) => {
                    let record = gate
                        .get(tool_call_id)
                        .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
                    // The grant may be gone because its server is. A call that cannot
                    // run is dropped with that error instead of asking about it.
                    self.live_tool_schema(&record.server_id, &record.tool_name)?;
                    guard.armed = false;
                    return Err(withdrawn);
                }
                Err(err) => return Err(err),
            };
        Ok(DecidedCall::Authorized {
            guard,
            record: Box::new(record),
            auto_approved_schema,
            _slot: slot,
        })
    }

    /// Waits for the user's decision on a built-in tool call and, only when it
    /// is approved, runs `execute` with the authorized record.
    ///
    /// Denial, a withdrawn grant, single execution, and cancellation behave exactly as in
    /// [`Self::await_and_execute`].
    pub async fn await_and_execute_builtin<F, Fut>(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        execute: F,
    ) -> Result<ToolCallRecord, ApprovalError>
    where
        F: FnOnce(ToolCallRecord) -> Fut,
        Fut: Future<Output = ToolCallOutput>,
    {
        self.await_and_execute_builtin_inner(tool_call_id, timeout, None, execute)
            .await
    }

    /// Like [`Self::await_and_execute_builtin`], but acquires a permit from
    /// `concurrency` after approval and holds it until execution finishes or is
    /// cancelled.
    pub async fn await_and_execute_builtin_with_limit<F, Fut>(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        concurrency: &tokio::sync::Semaphore,
        execute: F,
    ) -> Result<ToolCallRecord, ApprovalError>
    where
        F: FnOnce(ToolCallRecord) -> Fut,
        Fut: Future<Output = ToolCallOutput>,
    {
        self.await_and_execute_builtin_inner(tool_call_id, timeout, Some(concurrency), execute)
            .await
    }

    async fn await_and_execute_builtin_inner<F, Fut>(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        concurrency: Option<&tokio::sync::Semaphore>,
        execute: F,
    ) -> Result<ToolCallRecord, ApprovalError>
    where
        F: FnOnce(ToolCallRecord) -> Fut,
        Fut: Future<Output = ToolCallOutput>,
    {
        let permitted = std::future::ready(Ok(()));
        let (mut guard, record, _slot) = match self
            .await_decision(tool_call_id, permitted, concurrency)
            .await?
        {
            DecidedCall::Denied(record) => return Ok(*record),
            DecidedCall::Authorized {
                guard,
                record,
                _slot,
                ..
            } => (guard, *record, _slot),
        };
        if !self.inner.is_builtin_server(&record.server_id) {
            return Err(ApprovalError::UnknownServer(record.server_id));
        }
        guard.started = true;
        let output = tokio::time::timeout(timeout.min(MAX_CALL_TIMEOUT), execute(record))
            .await
            .unwrap_or_else(|_| error_output("tool call timed out"));
        let finished = self
            .inner
            .gate
            .finish(tool_call_id, output)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        guard.armed = false;
        Ok(finished)
    }

    /// Waits for the user's decision on `tool_call_id` and acts on it.
    ///
    /// * Denied → returns the record with the `"User denied this tool call"`
    ///   error output; the server is never contacted.
    /// * Approved → re-validates the approval under the gate's lock, verifies
    ///   any auto-approved tool definition has not changed, runs `tools/call` with
    ///   the server's configured `tool_timeout_secs` (falling back to `timeout`,
    ///   clamped to 10 minutes), and returns the completed record.
    /// * Approved only by an `Always allow` grant that has been withdrawn since
    ///   → [`ApprovalError::GrantWithdrawn`]. Nothing was sent and the call is
    ///   pending again: ask the user, then call this again with the same id.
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
        self.await_and_execute_if(tool_call_id, timeout, std::future::ready(Ok(())), || {})
            .await
    }

    /// Like [`Self::await_and_execute`], but runs `permit` once the call is approved and before
    /// anything is sent. `Err(reason)` returns the call as denied with that reason, whether the
    /// user or an `Always allow` grant approved it. Calls `on_authorized` when the wait for the
    /// decision is over and the tool is about to run.
    pub async fn await_and_execute_if(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        permit: impl Future<Output = Result<(), String>>,
        on_authorized: impl FnOnce(),
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.await_and_execute_if_inner(tool_call_id, timeout, None, permit, on_authorized)
            .await
    }

    /// Like [`Self::await_and_execute_if`], but acquires a permit from
    /// `concurrency` after approval and before `permit` and dispatch, holding
    /// it until execution finishes or is cancelled.
    pub async fn await_and_execute_if_with_limit(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        concurrency: &tokio::sync::Semaphore,
        permit: impl Future<Output = Result<(), String>>,
        on_authorized: impl FnOnce(),
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.await_and_execute_if_inner(
            tool_call_id,
            timeout,
            Some(concurrency),
            permit,
            on_authorized,
        )
        .await
    }

    async fn await_and_execute_if_inner(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        concurrency: Option<&tokio::sync::Semaphore>,
        permit: impl Future<Output = Result<(), String>>,
        on_authorized: impl FnOnce(),
    ) -> Result<ToolCallRecord, ApprovalError> {
        let gate = &self.inner.gate;
        let (mut guard, record, auto_approved_schema, _slot) = match self
            .await_decision(tool_call_id, permit, concurrency)
            .await?
        {
            DecidedCall::Denied(record) => return Ok(*record),
            DecidedCall::Authorized {
                guard,
                record,
                auto_approved_schema,
                _slot,
            } => (guard, *record, auto_approved_schema, _slot),
        };
        on_authorized();
        let output: ToolCallOutput = match self
            .callable_tool_with_timeout(&record.server_id, &record.tool_name)
        {
            Ok((client, tool_spec, server_timeout)) => {
                if let Some(expected_schema) = auto_approved_schema
                    && tool_spec.approval_binding() != expected_schema
                {
                    if let Some(key) = ToolAllowKey::new(&*record.server_id, &*record.tool_name) {
                        gate.revoke_tool_for_drift(key);
                    }
                    self.inner.bump();
                    error_output("tool call aborted: tool definition changed after auto-approval")
                } else {
                    let effective_timeout = server_timeout
                        .unwrap_or(timeout)
                        .clamp(Duration::from_millis(1), MAX_CALL_TIMEOUT);
                    let context = CallContext {
                        tool_name: record.tool_name.clone(),
                        conversation_id: gate.conversation_of(tool_call_id),
                    };
                    guard.started = true;
                    let (out, health) = client
                        .call_tool_checked(
                            &context,
                            record.arguments.clone(),
                            effective_timeout,
                            tool_spec.output_schema.as_ref(),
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
