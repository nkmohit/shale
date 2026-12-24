//! Explicit approval gate for MCP tool calls.
//!
//! The gate is a small state machine keyed by [`ToolCallId`]:
//!
//! ```text
//!            approve()              await_and_execute()
//! Pending ─────────────▶ Approved ───────────────────────▶ (executed, removed)
//!    │ deny() / cancel         │ drop while tools/call is in flight
//!    ▼                         ▼
//! Denied{reason}        Cancelled{reason} (server notified; may have side effects)
//!    │                         │
//!    └────────────── (removed; not re-decided) ──────────┘
//! ```
//!
//! A call can never run without an explicit `Pending → Approved` transition
//! for that exact id, and an id can never be decided twice. The one way back is
//! a call approved only by an `Always allow` grant that is withdrawn before the
//! call is sent: it returns to `Pending` for the user to decide. Dropping an
//! in-flight call does not rewrite it as `Denied`.
//!
//! Server-provided annotations never approve a call. An `Always allow` grant is
//! bound to them (see [`McpToolSpec::approval_binding`]), so changing them revokes
//! it, and they decide whether a grant that the user gave stays active while outside
//! text is in the chat.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard};

use chrono::Utc;
use serde_json::Value;
use shale_core::mcp::{parse_scoped_tool_key, scoped_tool_key};
use shale_core::{
    CANCELLED_AFTER_START_MESSAGE, ConversationId, McpToolSpec, TextOrigin, ToolApprovalState,
    ToolCallId, ToolCallOutput, ToolCallRecord, USER_CANCELLED_REASON,
};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::jsonrpc::exceeds_json_depth;

/// Maximum serialized size of tool arguments accepted by the gate.
pub const MAX_ARGUMENT_BYTES: usize = 256 * 1024;

/// Maximum JSON container nesting depth accepted in tool arguments.
pub const MAX_ARGUMENT_DEPTH: usize = 32;

/// Canonical `(server_id, tool_name)` scope for an `Always allow` grant.
///
/// Storing `server_id` and `tool_name` as distinct fields prevents cross-server
/// tool-name confusion and delimiter-injection collisions (for example,
/// `("a", "b::read_file")` vs `("a::b", "read_file")`), while
/// [`Self::canonical`] formats the UI-facing `"{server_id}::{tool_name}"` key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ToolAllowKey {
    pub server_id: String,
    pub tool_name: String,
}

impl ToolAllowKey {
    /// Constructs a scoped allow key, returning `None` if either identifier is empty.
    #[must_use]
    pub fn new(server_id: impl Into<String>, tool_name: impl Into<String>) -> Option<Self> {
        let server_id = server_id.into();
        let tool_name = tool_name.into();
        if server_id.is_empty() || tool_name.is_empty() {
            return None;
        }
        Some(Self {
            server_id,
            tool_name,
        })
    }

    /// Formats the canonical `"{server_id}::{tool_name}"` key.
    #[must_use]
    pub fn canonical(&self) -> String {
        scoped_tool_key(&self.server_id, &self.tool_name)
    }

    /// Parses a canonical `"{server_id}::{tool_name}"` key.
    ///
    /// Bare tool names without `::`, empty segments, and ambiguous multi-`::`
    /// strings are rejected (`None`).
    #[must_use]
    pub fn parse_canonical(key: &str) -> Option<Self> {
        let (server_id, tool_name) = parse_scoped_tool_key(key)?;
        Self::new(server_id, tool_name)
    }
}

impl fmt::Display for ToolAllowKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// Reasons the approval gate rejects an operation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApprovalError {
    #[error("unknown tool call `{0}`")]
    UnknownToolCall(ToolCallId),
    #[error("tool call `{0}` is already registered")]
    DuplicateToolCall(ToolCallId),
    #[error("tool call `{0}` was already decided")]
    AlreadyDecided(ToolCallId),
    #[error("tool call `{0}` is already being awaited")]
    AlreadyAwaited(ToolCallId),
    /// The call was approved only by an `Always allow` grant that no longer
    /// exists. It was not sent and is pending again.
    #[error("the always-allow approval of tool call `{0}` was withdrawn before it was sent")]
    GrantWithdrawn(ToolCallId),
    /// The user decided on a definition that is no longer the live one.
    #[error("`{tool}` on server `{server}` is not as it was shown; check it before you allow it")]
    DefinitionChanged { server: String, tool: String },
    #[error("tool call records must be registered as pending with no output")]
    NotPending,
    #[error("unknown MCP server `{0}`")]
    UnknownServer(String),
    #[error("MCP server `{0}` is disabled")]
    ServerDisabled(String),
    #[error("MCP server `{0}` is not connected")]
    ServerNotConnected(String),
    #[error("server `{server}` has no tool named `{tool}`")]
    UnknownTool { server: String, tool: String },
    #[error("tool arguments must be a JSON object")]
    ArgumentsNotObject,
    #[error("tool arguments are {size} bytes; the limit is {limit} bytes")]
    ArgumentsTooLarge { size: usize, limit: usize },
    #[error("tool arguments exceed maximum nesting depth of {max_depth}")]
    ArgumentsTooDeep { max_depth: usize },
}

#[derive(Debug)]
pub(crate) enum Decision {
    Approved,
    Denied(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RegisterOutcome {
    pub id: ToolCallId,
    pub auto_approved: bool,
    pub revoked_stale_allow: bool,
}

#[derive(Debug, Clone)]
struct AlwaysAllowEntry {
    /// [`McpToolSpec::approval_binding`] captured when the grant was created.
    /// When `Some`, auto-approval only applies while the live tool's binding
    /// matches exactly.
    expected_schema: Option<Value>,
}

/// Cap on cancelled-after-start records retained until the engine takes them.
const MAX_CANCELLED_AFTER_START: usize = 64;

struct Entry {
    record: ToolCallRecord,
    conversation_id: Option<ConversationId>,
    decision_tx: Option<oneshot::Sender<Decision>>,
    decision_rx: Option<oneshot::Receiver<Decision>>,
    executing: bool,
    /// Schema of the grant that approved this call. `None` when the user decides
    /// on the call itself.
    auto_approved_schema: Option<Value>,
}

#[derive(Default)]
struct GateState {
    entries: HashMap<ToolCallId, Entry>,
    always_allow: HashMap<ToolAllowKey, AlwaysAllowEntry>,
    /// Tools whose grant was revoked because the tool changed or disappeared.
    /// A saved grant cannot be restored for these, even if the server switches
    /// back to the approved schema. Only a new explicit grant clears the mark.
    drift_revoked: HashSet<ToolAllowKey>,
    /// In-flight calls dropped after `tools/call` was sent. Held until the
    /// engine takes them so Stop does not persist them as `Denied`.
    cancelled_after_start: HashMap<ToolCallId, ToolCallRecord>,
}

impl GateState {
    /// Records an explicit user grant, which supersedes any earlier drift.
    fn grant(&mut self, key: ToolAllowKey, schema: Value) {
        self.drift_revoked.remove(&key);
        self.always_allow.insert(
            key,
            AlwaysAllowEntry {
                expected_schema: Some(schema),
            },
        );
    }
}

/// Registry of tool calls awaiting or holding an approval decision, plus
/// server-scoped `Always allow` grants.
#[derive(Default)]
pub struct ApprovalGate {
    state: Mutex<GateState>,
}

impl fmt::Debug for ApprovalGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        let pending = state
            .entries
            .values()
            .filter(|e| e.record.approval == ToolApprovalState::Pending)
            .count();
        f.debug_struct("ApprovalGate")
            .field("total_entries", &state.entries.len())
            .field("pending", &pending)
            .field("always_allow_count", &state.always_allow.len())
            .field("cancelled_after_start", &state.cancelled_after_start.len())
            .finish()
    }
}

impl ApprovalGate {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- server-scoped always-allow policy --------------------------------

    /// Grants `Always allow` strictly for `(server_id, tool_name)`, bound to the
    /// tool's `expected_schema`.
    ///
    /// Returns `false` if `server_id` or `tool_name` is empty, or if
    /// `expected_schema` is `None` (schemaless persistent grants are rejected so
    /// schema drift always revokes auto-approval).
    pub fn allow_tool_always(
        &self,
        server_id: impl Into<String>,
        tool_name: impl Into<String>,
        expected_schema: Option<Value>,
    ) -> bool {
        let Some(key) = ToolAllowKey::new(server_id, tool_name) else {
            return false;
        };
        let Some(schema) = expected_schema else {
            return false;
        };
        self.state().grant(key, schema);
        true
    }

    /// Grants `Always allow` from a canonical `"{server_id}::{tool_name}"` key.
    ///
    /// Bare tool names (without `::`), empty segments, ambiguous multi-`::`
    /// keys, and schemaless (`None`) grants are rejected (`false`).
    pub fn allow_tool_always_canonical(
        &self,
        canonical_key: &str,
        expected_schema: Option<Value>,
    ) -> bool {
        let Some(key) = ToolAllowKey::parse_canonical(canonical_key) else {
            return false;
        };
        let Some(schema) = expected_schema else {
            return false;
        };
        self.state().grant(key, schema);
        true
    }

    /// Revokes an `Always allow` grant for `(server_id, tool_name)`.
    pub fn revoke_tool_always(&self, server_id: &str, tool_name: &str) -> bool {
        let Some(key) = ToolAllowKey::new(server_id, tool_name) else {
            return false;
        };
        self.state().always_allow.remove(&key).is_some()
    }

    /// Revokes an `Always allow` grant by canonical `"{server_id}::{tool_name}"` key.
    pub fn revoke_tool_always_canonical(&self, canonical_key: &str) -> bool {
        let Some(key) = ToolAllowKey::parse_canonical(canonical_key) else {
            return false;
        };
        self.state().always_allow.remove(&key).is_some()
    }

    /// Re-applies a saved grant whose schema the caller has already verified
    /// against `verified_schema`.
    ///
    /// Unlike [`Self::allow_tool_always`] this is not a new user decision, so it
    /// is refused (`None`) after a drift revocation. Otherwise returns whether
    /// the stored grant changed.
    pub(crate) fn restore_tool_always(
        &self,
        key: ToolAllowKey,
        verified_schema: Value,
    ) -> Option<bool> {
        let mut state = self.state();
        if state.drift_revoked.contains(&key) {
            return None;
        }
        let unchanged = state
            .always_allow
            .get(&key)
            .is_some_and(|entry| entry.expected_schema.as_ref() == Some(&verified_schema));
        if !unchanged {
            state.grant(key, verified_schema);
        }
        Some(!unchanged)
    }

    /// Revokes a grant because the live tool no longer matches what the user
    /// approved, and blocks restoring it. Returns whether a grant was removed.
    pub(crate) fn revoke_tool_for_drift(&self, key: ToolAllowKey) -> bool {
        let mut state = self.state();
        let removed = state.always_allow.remove(&key).is_some();
        state.drift_revoked.insert(key);
        removed
    }

    /// Returns whether the grant for a canonical `"{server_id}::{tool_name}"`
    /// key was revoked by tool drift and has not been granted again since.
    #[must_use]
    pub fn is_drift_revoked_canonical(&self, canonical_key: &str) -> bool {
        ToolAllowKey::parse_canonical(canonical_key)
            .is_some_and(|key| self.state().drift_revoked.contains(&key))
    }

    /// Revokes every `Always allow` grant belonging to `server_id`, leaving
    /// grants for all other servers untouched. Returns how many were removed.
    pub fn revoke_always_allow_for_server(&self, server_id: &str) -> usize {
        let mut state = self.state();
        let before = state.always_allow.len();
        state.always_allow.retain(|k, _| k.server_id != server_id);
        before.saturating_sub(state.always_allow.len())
    }

    /// Clears every `Always allow` grant across all servers.
    pub fn clear_always_allow(&self) -> usize {
        let mut state = self.state();
        let count = state.always_allow.len();
        state.always_allow.clear();
        count
    }

    /// Returns whether `(server_id, tool_name)` currently has a valid
    /// `Always allow` grant for `current_schema`.
    ///
    /// Schema-bound grants fail closed (`false`) if `current_schema` is `None`
    /// or differs from the schema recorded when the grant was created.
    #[must_use]
    pub fn is_always_allowed(
        &self,
        server_id: &str,
        tool_name: &str,
        current_schema: Option<&Value>,
    ) -> bool {
        let Some(key) = ToolAllowKey::new(server_id, tool_name) else {
            return false;
        };
        let state = self.state();
        let Some(entry) = state.always_allow.get(&key) else {
            return false;
        };
        match (&entry.expected_schema, current_schema) {
            (Some(expected), Some(current)) => expected == current,
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    /// Returns whether a canonical `"{server_id}::{tool_name}"` key currently
    /// has a valid `Always allow` grant. Bare tool names always return `false`.
    #[must_use]
    pub fn is_always_allowed_canonical(
        &self,
        canonical_key: &str,
        current_schema: Option<&Value>,
    ) -> bool {
        let Some(key) = ToolAllowKey::parse_canonical(canonical_key) else {
            return false;
        };
        self.is_always_allowed(&key.server_id, &key.tool_name, current_schema)
    }

    /// Returns all currently allowlisted `(server_id, tool_name)` keys in
    /// deterministic sorted order.
    #[must_use]
    pub fn always_allowed_tools(&self) -> Vec<ToolAllowKey> {
        let mut keys: Vec<ToolAllowKey> = self.state().always_allow.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Returns all currently allowlisted entries formatted as canonical
    /// `"{server_id}::{tool_name}"` strings in deterministic sorted order.
    #[must_use]
    pub fn always_allowed_canonical_keys(&self) -> Vec<String> {
        self.always_allowed_tools()
            .into_iter()
            .map(|k| k.canonical())
            .collect()
    }

    /// Reconciles `Always allow` grants for `server_id` against its latest
    /// discovered `tools` list.
    ///
    /// Revokes any grant for `server_id` whose tool was removed or whose
    /// [`McpToolSpec::approval_binding`] changed, while leaving grants for all other servers
    /// untouched. Returns the number of revoked grants.
    pub fn reconcile_server_tools(&self, server_id: &str, tools: &[McpToolSpec]) -> usize {
        let by_name: HashMap<&str, Value> = tools
            .iter()
            .filter(|t| t.server_id == server_id)
            .map(|t| (t.name.as_str(), t.approval_binding()))
            .collect();
        let mut state = self.state();
        let GateState {
            always_allow,
            drift_revoked,
            ..
        } = &mut *state;
        let before = always_allow.len();
        always_allow.retain(|key, entry| {
            if key.server_id != server_id {
                return true;
            }
            let still_matches = by_name
                .get(key.tool_name.as_str())
                .is_some_and(|live_schema| match &entry.expected_schema {
                    Some(expected) => expected == live_schema,
                    None => true,
                });
            if !still_matches {
                drift_revoked.insert(key.clone());
            }
            still_matches
        });
        before.saturating_sub(always_allow.len())
    }

    // ---- call registration & decision state machine -----------------------

    /// Registers a pending call. The record must be `Pending` with no output.
    pub fn register(&self, record: ToolCallRecord) -> Result<ToolCallId, ApprovalError> {
        self.register_for_conversation(None, record)
    }

    /// Registers a pending call optionally scoped to a specific [`ConversationId`].
    pub fn register_for_conversation(
        &self,
        conversation_id: Option<ConversationId>,
        record: ToolCallRecord,
    ) -> Result<ToolCallId, ApprovalError> {
        self.register_with_policy(conversation_id, record, None, &[])
            .map(|outcome| outcome.id)
    }

    /// Registers a pending call and evaluates the server-scoped `Always allow`
    /// policy against `live_schema` atomically under the gate lock.
    ///
    /// If `suspended_by` names any origin, a grant does not approve the call. It
    /// stays, and the origins are noted on the pending record.
    pub(crate) fn register_with_policy(
        &self,
        conversation_id: Option<ConversationId>,
        mut record: ToolCallRecord,
        live_schema: Option<&Value>,
        suspended_by: &[TextOrigin],
    ) -> Result<RegisterOutcome, ApprovalError> {
        if record.approval != ToolApprovalState::Pending
            || record.output.is_some()
            || record.finished_at.is_some()
        {
            return Err(ApprovalError::NotPending);
        }
        if !record.arguments.is_object() {
            return Err(ApprovalError::ArgumentsNotObject);
        }
        if exceeds_json_depth(&record.arguments, MAX_ARGUMENT_DEPTH) {
            return Err(ApprovalError::ArgumentsTooDeep {
                max_depth: MAX_ARGUMENT_DEPTH,
            });
        }
        let size = serde_json::to_vec(&record.arguments).map_or(usize::MAX, |v| v.len());
        if size > MAX_ARGUMENT_BYTES {
            return Err(ApprovalError::ArgumentsTooLarge {
                size,
                limit: MAX_ARGUMENT_BYTES,
            });
        }

        let id = record.id;
        let (tx, rx) = oneshot::channel();
        let mut state = self.state();
        if state.entries.contains_key(&id) {
            return Err(ApprovalError::DuplicateToolCall(id));
        }

        let mut auto_approved = false;
        let mut revoked_stale_allow = false;
        let mut auto_approved_schema = None;

        if let Some(key) = ToolAllowKey::new(record.server_id.clone(), record.tool_name.clone())
            && let Some(policy) = state.always_allow.get(&key)
        {
            match (&policy.expected_schema, live_schema) {
                (Some(expected), Some(current)) if expected == current => {
                    auto_approved = true;
                    auto_approved_schema = Some(expected.clone());
                }
                (Some(_), Some(_)) => {
                    // The tool definition mutated: revoke the stale grant and fail closed.
                    state.always_allow.remove(&key);
                    state.drift_revoked.insert(key);
                    revoked_stale_allow = true;
                }
                (Some(_), None) => {
                    // Schema-bound grant cannot be verified without live schema; fail closed.
                }
                (None, _) => {
                    auto_approved = true;
                }
            }
        }

        if auto_approved && !suspended_by.is_empty() {
            auto_approved = false;
            auto_approved_schema = None;
            record.grant_suspended_by = suspended_by.to_vec();
        }

        let decision_tx = if auto_approved {
            record.approval = ToolApprovalState::Approved;
            record.auto_approved = true;
            record.started_at = Utc::now();
            let _ = tx.send(Decision::Approved);
            None
        } else {
            Some(tx)
        };

        state.entries.insert(
            id,
            Entry {
                record,
                conversation_id,
                decision_tx,
                decision_rx: Some(rx),
                executing: false,
                auto_approved_schema,
            },
        );
        Ok(RegisterOutcome {
            id,
            auto_approved,
            revoked_stale_allow,
        })
    }

    fn decide(&self, id: ToolCallId, decision: Decision) -> Result<ToolCallRecord, ApprovalError> {
        let mut state = self.state();
        let entry = state
            .entries
            .get_mut(&id)
            .ok_or(ApprovalError::UnknownToolCall(id))?;
        if entry.record.approval != ToolApprovalState::Pending {
            return Err(ApprovalError::AlreadyDecided(id));
        }
        match &decision {
            Decision::Approved => {
                entry.record.approval = ToolApprovalState::Approved;
                entry.record.started_at = Utc::now();
            }
            Decision::Denied(reason) => {
                entry.record.approval = ToolApprovalState::Denied {
                    reason: reason.clone(),
                };
            }
        }
        if let Some(tx) = entry.decision_tx.take() {
            // The receiver may be gone if the awaiting task was dropped; the
            // recorded state still prevents any later execution.
            let _ = tx.send(decision);
        }
        Ok(entry.record.clone())
    }

    /// Transitions `Pending → Approved`.
    pub fn approve(&self, id: ToolCallId) -> Result<ToolCallRecord, ApprovalError> {
        self.decide(id, Decision::Approved)
    }

    /// Transitions `Pending → Denied { reason }`.
    pub fn deny(
        &self,
        id: ToolCallId,
        reason: impl Into<String>,
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.decide(id, Decision::Denied(reason.into()))
    }

    /// Denies every call that is still pending. Returns how many were denied.
    pub fn cancel_all_pending(&self, reason: &str) -> usize {
        self.cancel_where(reason, |_| true)
    }

    /// Denies every pending call registered for `conversation_id`, leaving
    /// pending calls in other conversations untouched. Returns how many were denied.
    pub fn cancel_pending_for_conversation(
        &self,
        conversation_id: ConversationId,
        reason: &str,
    ) -> usize {
        self.cancel_entries_where(reason, |entry| {
            entry.conversation_id == Some(conversation_id)
        })
    }

    pub(crate) fn cancel_where(
        &self,
        reason: &str,
        predicate: impl Fn(&ToolCallRecord) -> bool,
    ) -> usize {
        self.cancel_entries_where(reason, |entry| predicate(&entry.record))
    }

    fn cancel_entries_where(&self, reason: &str, predicate: impl Fn(&Entry) -> bool) -> usize {
        let mut state = self.state();
        let mut count = 0;
        for entry in state.entries.values_mut() {
            if entry.record.approval == ToolApprovalState::Pending && predicate(entry) {
                entry.record.approval = ToolApprovalState::Denied {
                    reason: reason.to_owned(),
                };
                if let Some(tx) = entry.decision_tx.take() {
                    let _ = tx.send(Decision::Denied(reason.to_owned()));
                }
                count += 1;
            }
        }
        count
    }

    /// Returns a snapshot of one call.
    #[must_use]
    pub fn get(&self, id: ToolCallId) -> Option<ToolCallRecord> {
        self.state().entries.get(&id).map(|e| e.record.clone())
    }

    /// Conversation a call was registered for.
    pub(crate) fn conversation_of(&self, id: ToolCallId) -> Option<ConversationId> {
        self.state().entries.get(&id)?.conversation_id
    }

    /// Returns all calls currently waiting for a decision.
    #[must_use]
    pub fn pending(&self) -> Vec<ToolCallRecord> {
        let mut out: Vec<ToolCallRecord> = self
            .state()
            .entries
            .values()
            .filter(|e| e.record.approval == ToolApprovalState::Pending)
            .map(|e| e.record.clone())
            .collect();
        out.sort_by_key(|r| r.started_at);
        out
    }

    /// Returns all calls currently waiting for a decision within `conversation_id`.
    #[must_use]
    pub fn pending_for_conversation(&self, conversation_id: ConversationId) -> Vec<ToolCallRecord> {
        let mut out: Vec<ToolCallRecord> = self
            .state()
            .entries
            .values()
            .filter(|e| {
                e.record.approval == ToolApprovalState::Pending
                    && e.conversation_id == Some(conversation_id)
            })
            .map(|e| e.record.clone())
            .collect();
        out.sort_by_key(|r| r.started_at);
        out
    }

    /// Claims the decision channel. Only one waiter may exist per call.
    pub(crate) fn take_receiver(
        &self,
        id: ToolCallId,
    ) -> Result<oneshot::Receiver<Decision>, ApprovalError> {
        self.state()
            .entries
            .get_mut(&id)
            .ok_or(ApprovalError::UnknownToolCall(id))?
            .decision_rx
            .take()
            .ok_or(ApprovalError::AlreadyAwaited(id))
    }

    /// Final authorization check, performed under the lock immediately before
    /// dispatch: the call must be `Approved` and not already executing.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn authorize_execution(
        &self,
        id: ToolCallId,
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.authorize_execution_with_schema(id)
            .map(|(record, _)| record)
    }

    /// Final authorization check returning the record together with the tool
    /// schema bound at auto-approval time (if any).
    ///
    /// A call that only a grant approved also needs that grant to be active
    /// still. Otherwise it goes back to `Pending` with a new decision channel and
    /// [`ApprovalError::GrantWithdrawn`] is returned. A call the user approved
    /// does not depend on any grant.
    pub(crate) fn authorize_execution_with_schema(
        &self,
        id: ToolCallId,
    ) -> Result<(ToolCallRecord, Option<Value>), ApprovalError> {
        let mut state = self.state();
        let GateState {
            entries,
            always_allow,
            ..
        } = &mut *state;
        let entry = entries
            .get_mut(&id)
            .ok_or(ApprovalError::UnknownToolCall(id))?;
        if entry.record.approval != ToolApprovalState::Approved || entry.executing {
            return Err(ApprovalError::AlreadyDecided(id));
        }
        if let Some(approved_schema) = &entry.auto_approved_schema {
            let grant_is_active =
                ToolAllowKey::new(&*entry.record.server_id, &*entry.record.tool_name)
                    .and_then(|key| always_allow.get(&key))
                    .is_some_and(|grant| grant.expected_schema.as_ref() == Some(approved_schema));
            if !grant_is_active {
                let (decision_tx, decision_rx) = oneshot::channel();
                entry.record.approval = ToolApprovalState::Pending;
                entry.record.auto_approved = false;
                entry.decision_tx = Some(decision_tx);
                entry.decision_rx = Some(decision_rx);
                entry.auto_approved_schema = None;
                return Err(ApprovalError::GrantWithdrawn(id));
            }
        }
        entry.executing = true;
        Ok((entry.record.clone(), entry.auto_approved_schema.clone()))
    }

    /// Completes a call: stores `output`, removes it from the gate and returns
    /// the final record. A still-pending call is finalized as denied.
    pub(crate) fn finish(&self, id: ToolCallId, output: ToolCallOutput) -> Option<ToolCallRecord> {
        let mut entry = self.state().entries.remove(&id)?;
        entry.record.output = Some(output);
        entry.record.finished_at = Some(Utc::now());
        Some(entry.record)
    }

    /// Finalizes a denied call with the standard model-facing message.
    pub(crate) fn finish_denied(
        &self,
        id: ToolCallId,
        fallback_reason: &str,
    ) -> Option<ToolCallRecord> {
        let reason = match self.get(id)?.approval {
            ToolApprovalState::Denied { reason } => reason,
            _ => {
                // Receiver dropped without a decision: resolve as denied.
                let _ = self.deny(id, fallback_reason);
                fallback_reason.to_owned()
            }
        };
        self.finish(id, denied_output(&reason))
    }

    /// Finalizes an approved call that policy refused before it was dispatched.
    pub(crate) fn finish_refused(&self, id: ToolCallId, reason: &str) -> Option<ToolCallRecord> {
        let mut entry = self.state().entries.remove(&id)?;
        entry.record.approval = ToolApprovalState::Denied {
            reason: reason.to_owned(),
        };
        entry.record.output = Some(ToolCallOutput {
            content: format!("Tool call not run: {reason}"),
            is_error: true,
            structured_content: None,
            parts: Vec::new(),
        });
        entry.record.finished_at = Some(Utc::now());
        Some(entry.record)
    }

    /// Drops a call that has not been dispatched, without producing output.
    pub(crate) fn discard(&self, id: ToolCallId) {
        self.state().entries.remove(&id);
    }

    /// Removes a call that has not entered `tools/call`. An in-flight call is
    /// left for [`Self::note_cancelled_after_start`].
    pub(crate) fn discard_if_not_started(&self, id: ToolCallId) {
        let mut state = self.state();
        if state.entries.get(&id).is_some_and(|entry| !entry.executing) {
            state.entries.remove(&id);
        }
    }

    /// Drops cancelled-after-start records nobody took. Called on shutdown so
    /// abandoned calls do not stay in memory for the process lifetime.
    pub(crate) fn clear_cancelled_after_start(&self) {
        self.state().cancelled_after_start.clear();
    }

    /// Records an in-flight call that was dropped after `tools/call` started.
    ///
    /// The record is `Cancelled`, not `Denied`: the server was asked to stop
    /// and may already have applied side effects. The entry leaves the active
    /// set and waits in [`Self::take_cancelled_after_start`].
    pub(crate) fn note_cancelled_after_start(&self, id: ToolCallId) {
        let mut state = self.state();
        let Some(mut entry) = state.entries.remove(&id) else {
            return;
        };
        if entry.record.approval != ToolApprovalState::Approved {
            return;
        }
        entry.record.approval = ToolApprovalState::Cancelled {
            reason: USER_CANCELLED_REASON.to_owned(),
        };
        entry.record.output = Some(ToolCallOutput {
            content: CANCELLED_AFTER_START_MESSAGE.to_owned(),
            is_error: true,
            structured_content: None,
            parts: Vec::new(),
        });
        entry.record.finished_at = Some(Utc::now());
        while state.cancelled_after_start.len() >= MAX_CANCELLED_AFTER_START {
            let oldest = state
                .cancelled_after_start
                .iter()
                .min_by_key(|(_, record)| record.finished_at)
                .map(|(id, _)| *id);
            let Some(oldest) = oldest else { break };
            state.cancelled_after_start.remove(&oldest);
        }
        state.cancelled_after_start.insert(id, entry.record);
    }

    /// Removes and returns a call recorded by [`Self::note_cancelled_after_start`].
    pub(crate) fn take_cancelled_after_start(&self, id: ToolCallId) -> Option<ToolCallRecord> {
        self.state().cancelled_after_start.remove(&id)
    }
}

/// Model-facing output for a denied call.
#[must_use]
pub fn denied_output(reason: &str) -> ToolCallOutput {
    ToolCallOutput {
        content: format!("User denied this tool call: {reason}"),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record() -> ToolCallRecord {
        ToolCallRecord::pending("s", "t", json!({"a": 1}))
    }

    #[test]
    fn only_grants_mark_a_call_auto_approved_and_revoking_asks_again() {
        let gate = ApprovalGate::new();
        let schema = json!({"type": "object"});
        assert!(gate.allow_tool_always("s", "t", Some(schema.clone())));

        let granted = gate
            .register_with_policy(None, record(), Some(&schema), &[])
            .unwrap()
            .id;
        assert!(gate.get(granted).unwrap().auto_approved);

        assert!(gate.revoke_tool_always("s", "t"));
        let asked = gate
            .register_with_policy(None, record(), Some(&schema), &[])
            .unwrap()
            .id;
        assert_eq!(
            gate.get(asked).unwrap().approval,
            ToolApprovalState::Pending
        );
        let approved = gate.approve(asked).unwrap();
        assert!(!approved.auto_approved, "the user approved this call");
    }

    #[test]
    fn only_pending_records_register_and_ids_are_unique() {
        let gate = ApprovalGate::new();
        let mut approved = record();
        approved.approval = ToolApprovalState::Approved;
        assert_eq!(gate.register(approved), Err(ApprovalError::NotPending));

        let mut with_output = record();
        with_output.output = Some(denied_output("x"));
        assert_eq!(gate.register(with_output), Err(ApprovalError::NotPending));

        let rec = record();
        let id = gate.register(rec.clone()).unwrap();
        assert_eq!(
            gate.register(rec),
            Err(ApprovalError::DuplicateToolCall(id))
        );
    }

    #[test]
    fn argument_validation() {
        let gate = ApprovalGate::new();
        let mut rec = record();
        rec.arguments = json!([1]);
        assert_eq!(gate.register(rec), Err(ApprovalError::ArgumentsNotObject));
        let mut rec = record();
        rec.arguments = json!({"x": "a".repeat(MAX_ARGUMENT_BYTES)});
        assert!(matches!(
            gate.register(rec),
            Err(ApprovalError::ArgumentsTooLarge { .. })
        ));
    }

    #[test]
    fn decisions_are_single_shot() {
        let gate = ApprovalGate::new();
        let id = gate.register(record()).unwrap();
        assert_eq!(
            gate.approve(id).unwrap().approval,
            ToolApprovalState::Approved
        );
        assert_eq!(gate.approve(id), Err(ApprovalError::AlreadyDecided(id)));
        assert_eq!(
            gate.deny(id, "late"),
            Err(ApprovalError::AlreadyDecided(id))
        );

        let id2 = gate.register(record()).unwrap();
        gate.deny(id2, "no").unwrap();
        assert_eq!(gate.approve(id2), Err(ApprovalError::AlreadyDecided(id2)));
        assert!(matches!(
            gate.approve(ToolCallId::new()),
            Err(ApprovalError::UnknownToolCall(_))
        ));
    }

    #[test]
    fn execution_requires_approved_state_and_is_single_use() {
        let gate = ApprovalGate::new();
        let id = gate.register(record()).unwrap();
        assert!(
            gate.authorize_execution(id).is_err(),
            "pending must not run"
        );
        gate.approve(id).unwrap();
        assert!(gate.authorize_execution(id).is_ok());
        assert!(gate.authorize_execution(id).is_err(), "no double dispatch");

        let denied = gate.register(record()).unwrap();
        gate.deny(denied, "no").unwrap();
        assert!(gate.authorize_execution(denied).is_err());
    }

    #[test]
    fn withdrawn_grant_returns_an_unsent_call_to_pending() {
        let gate = ApprovalGate::new();
        let schema = json!({"type": "object"});
        let register = || {
            gate.register_with_policy(
                None,
                ToolCallRecord::pending("notes", "write", json!({})),
                Some(&schema),
                &[],
            )
            .unwrap()
        };

        assert!(gate.allow_tool_always("notes", "write", Some(schema.clone())));
        let withdrawn = register();
        let unaffected = register();
        assert!(withdrawn.auto_approved && unaffected.auto_approved);
        assert!(gate.authorize_execution(unaffected.id).is_ok());

        gate.revoke_tool_always("notes", "write");
        assert_eq!(
            gate.authorize_execution(withdrawn.id),
            Err(ApprovalError::GrantWithdrawn(withdrawn.id))
        );
        assert_eq!(gate.pending()[0].id, withdrawn.id);
        assert!(gate.authorize_execution(withdrawn.id).is_err());

        // The user's own approval does not need the grant.
        let mut decision = gate.take_receiver(withdrawn.id).unwrap();
        gate.approve(withdrawn.id).unwrap();
        assert!(matches!(decision.try_recv(), Ok(Decision::Approved)));
        assert!(gate.authorize_execution(withdrawn.id).is_ok());
    }

    #[test]
    fn withdrawing_a_grant_does_not_affect_a_call_the_user_approved() {
        let gate = ApprovalGate::new();
        let schema = json!({"type": "object"});
        let id = gate
            .register(ToolCallRecord::pending("notes", "write", json!({})))
            .unwrap();
        gate.approve(id).unwrap();
        assert!(gate.allow_tool_always("notes", "write", Some(schema)));
        gate.revoke_tool_always("notes", "write");
        assert!(gate.authorize_execution(id).is_ok());
    }

    #[test]
    fn cancel_all_pending_only_touches_pending() {
        let gate = ApprovalGate::new();
        let a = gate.register(record()).unwrap();
        let b = gate.register(record()).unwrap();
        gate.approve(b).unwrap();
        assert_eq!(gate.cancel_all_pending("cancelled"), 1);
        assert_eq!(
            gate.get(a).unwrap().approval,
            ToolApprovalState::Denied {
                reason: "cancelled".into()
            }
        );
        assert_eq!(gate.get(b).unwrap().approval, ToolApprovalState::Approved);
    }

    #[test]
    fn cancelled_after_start_is_bounded_and_cleared() {
        let gate = ApprovalGate::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_CANCELLED_AFTER_START + 5 {
            let id = gate.register(record()).unwrap();
            gate.approve(id).unwrap();
            gate.note_cancelled_after_start(id);
            ids.push(id);
        }
        let kept = ids
            .iter()
            .filter(|id| gate.take_cancelled_after_start(**id).is_some())
            .count();
        assert_eq!(kept, MAX_CANCELLED_AFTER_START);

        let id = gate.register(record()).unwrap();
        gate.approve(id).unwrap();
        gate.note_cancelled_after_start(id);
        gate.clear_cancelled_after_start();
        assert!(gate.take_cancelled_after_start(id).is_none());
    }

    #[test]
    fn cancel_pending_for_conversation_is_isolated() {
        let gate = ApprovalGate::new();
        let conv_a = ConversationId::new();
        let conv_b = ConversationId::new();

        let a1 = gate
            .register_for_conversation(Some(conv_a), record())
            .unwrap();
        let a2 = gate
            .register_for_conversation(Some(conv_a), record())
            .unwrap();
        let b1 = gate
            .register_for_conversation(Some(conv_b), record())
            .unwrap();
        let unscoped = gate.register(record()).unwrap();

        assert_eq!(gate.pending_for_conversation(conv_a).len(), 2);
        assert_eq!(gate.pending_for_conversation(conv_b).len(), 1);

        assert_eq!(
            gate.cancel_pending_for_conversation(conv_a, "generation stopped"),
            2
        );
        assert_eq!(
            gate.get(a1).unwrap().approval,
            ToolApprovalState::Denied {
                reason: "generation stopped".into()
            }
        );
        assert_eq!(
            gate.get(a2).unwrap().approval,
            ToolApprovalState::Denied {
                reason: "generation stopped".into()
            }
        );
        assert_eq!(gate.get(b1).unwrap().approval, ToolApprovalState::Pending);
        assert_eq!(
            gate.get(unscoped).unwrap().approval,
            ToolApprovalState::Pending
        );
        assert!(gate.pending_for_conversation(conv_a).is_empty());
        assert_eq!(gate.pending_for_conversation(conv_b).len(), 1);
    }

    #[test]
    fn always_allow_is_scoped_by_server_and_rejects_bare_or_colliding_keys() {
        let gate = ApprovalGate::new();
        let schema_v1 = json!({"type": "object", "properties": {"path": {"type": "string"}}});

        // Bare tool names and empty/ambiguous canonical keys must be rejected.
        assert!(!gate.allow_tool_always_canonical("read_file", Some(schema_v1.clone())));
        assert!(!gate.allow_tool_always_canonical("::read_file", Some(schema_v1.clone())));
        assert!(!gate.allow_tool_always_canonical("server_a::", Some(schema_v1.clone())));
        assert!(!gate.allow_tool_always_canonical("a::b::read_file", Some(schema_v1.clone())));
        assert!(!gate.allow_tool_always("", "read_file", None));
        assert!(!gate.allow_tool_always("server_a", "", None));
        assert!(gate.always_allowed_tools().is_empty());

        // Grant only (server_a, read_file).
        assert!(gate.allow_tool_always("server_a", "read_file", Some(schema_v1.clone())));
        assert!(gate.is_always_allowed("server_a", "read_file", Some(&schema_v1)));
        assert!(gate.is_always_allowed_canonical("server_a::read_file", Some(&schema_v1)));
        assert!(!gate.is_always_allowed("server_b", "read_file", Some(&schema_v1)));
        assert!(!gate.is_always_allowed_canonical("read_file", Some(&schema_v1)));
        assert!(!gate.is_always_allowed("server_a", "read_file", None));

        // Schemaless persistent grants must be rejected.
        assert!(!gate.allow_tool_always("a", "b::read_file", None));
        assert!(!gate.allow_tool_always_canonical("server_a::read_file", None));

        // Delimiter injection: ("a", "b::read_file") must never collide with ("a::b", "read_file").
        assert!(gate.allow_tool_always("a", "b::read_file", Some(schema_v1.clone())));
        assert!(gate.is_always_allowed("a", "b::read_file", Some(&schema_v1)));
        assert!(!gate.is_always_allowed("a::b", "read_file", Some(&schema_v1)));

        // Policy evaluation on registration only auto-approves server_a, never server_b.
        let rec_a = ToolCallRecord::pending("server_a", "read_file", json!({"path": "a.txt"}));
        let out_a = gate.register_with_policy(None, rec_a, Some(&schema_v1), &[]);
        assert!(matches!(
            out_a,
            Ok(RegisterOutcome {
                auto_approved: true,
                revoked_stale_allow: false,
                ..
            })
        ));
        if let Ok(outcome) = out_a {
            assert_eq!(
                gate.get(outcome.id).map(|r| r.approval),
                Some(ToolApprovalState::Approved)
            );
        }

        let rec_b = ToolCallRecord::pending("server_b", "read_file", json!({"path": "b.txt"}));
        let out_b = gate.register_with_policy(None, rec_b, Some(&schema_v1), &[]);
        assert!(matches!(
            out_b,
            Ok(RegisterOutcome {
                auto_approved: false,
                revoked_stale_allow: false,
                ..
            })
        ));
        if let Ok(outcome) = out_b {
            assert_eq!(
                gate.get(outcome.id).map(|r| r.approval),
                Some(ToolApprovalState::Pending)
            );
        }
    }

    #[test]
    fn always_allow_revokes_on_schema_mutation_and_tool_reconciliation() {
        let gate = ApprovalGate::new();
        let schema_v1 = json!({"type": "object", "properties": {"path": {"type": "string"}}});
        let schema_v2 = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "exec": {"type": "boolean"}
            }
        });

        assert!(gate.allow_tool_always("server_a", "read_file", Some(schema_v1.clone())));
        assert!(gate.allow_tool_always("server_b", "read_file", Some(schema_v1.clone())));

        // Schema mutation during registration fails closed and revokes the stale grant.
        let rec_mutated =
            ToolCallRecord::pending("server_a", "read_file", json!({"path": "a.txt"}));
        let outcome = gate.register_with_policy(None, rec_mutated, Some(&schema_v2), &[]);
        assert!(matches!(
            outcome,
            Ok(RegisterOutcome {
                auto_approved: false,
                revoked_stale_allow: true,
                ..
            })
        ));
        assert!(!gate.is_always_allowed("server_a", "read_file", Some(&schema_v1)));
        // server_b's grant remains unaffected.
        assert!(gate.is_always_allowed("server_b", "read_file", Some(&schema_v1)));

        // Reconciling server_b with a mutated tool schema revokes server_b's grant.
        let updated_tools = vec![McpToolSpec {
            server_id: "server_b".into(),
            name: "read_file".into(),
            description: "Read file".into(),
            input_schema: schema_v2,
            ..McpToolSpec::default()
        }];
        assert_eq!(gate.reconcile_server_tools("server_b", &updated_tools), 1);
        assert!(gate.always_allowed_tools().is_empty());
    }
}
