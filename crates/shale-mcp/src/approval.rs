//! Explicit approval gate for MCP tool calls.
//!
//! The gate is a small state machine keyed by [`ToolCallId`]:
//!
//! ```text
//!            approve()              await_and_execute()
//! Pending ─────────────▶ Approved ───────────────────────▶ (executed, removed)
//!    │ deny() / cancel
//!    ▼
//! Denied{reason} ───────────────────────────────────────▶ (never executed, removed)
//! ```
//!
//! No other transition exists, so a call can never run without an explicit
//! `Pending → Approved` transition for that exact id, and an id can never be
//! decided twice. Server-provided annotations play no part in this module.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard};

use chrono::Utc;
use shale_core::{ConversationId, ToolApprovalState, ToolCallId, ToolCallOutput, ToolCallRecord};
use thiserror::Error;
use tokio::sync::oneshot;

use crate::jsonrpc::exceeds_json_depth;

/// Maximum serialized size of tool arguments accepted by the gate.
pub const MAX_ARGUMENT_BYTES: usize = 256 * 1024;

/// Maximum JSON container nesting depth accepted in tool arguments.
pub const MAX_ARGUMENT_DEPTH: usize = 32;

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

struct Entry {
    record: ToolCallRecord,
    conversation_id: Option<ConversationId>,
    decision_tx: Option<oneshot::Sender<Decision>>,
    decision_rx: Option<oneshot::Receiver<Decision>>,
    executing: bool,
}

/// Registry of tool calls awaiting or holding an approval decision.
#[derive(Default)]
pub struct ApprovalGate {
    entries: Mutex<HashMap<ToolCallId, Entry>>,
}

impl fmt::Debug for ApprovalGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let entries = self.entries();
        let pending = entries
            .values()
            .filter(|e| e.record.approval == ToolApprovalState::Pending)
            .count();
        f.debug_struct("ApprovalGate")
            .field("total_entries", &entries.len())
            .field("pending", &pending)
            .finish()
    }
}

impl ApprovalGate {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<ToolCallId, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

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
        let mut entries = self.entries();
        if entries.contains_key(&id) {
            return Err(ApprovalError::DuplicateToolCall(id));
        }
        entries.insert(
            id,
            Entry {
                record,
                conversation_id,
                decision_tx: Some(tx),
                decision_rx: Some(rx),
                executing: false,
            },
        );
        Ok(id)
    }

    fn decide(&self, id: ToolCallId, decision: Decision) -> Result<ToolCallRecord, ApprovalError> {
        let mut entries = self.entries();
        let entry = entries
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
        let mut entries = self.entries();
        let mut count = 0;
        for entry in entries.values_mut() {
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
        self.entries().get(&id).map(|e| e.record.clone())
    }

    /// Returns all calls currently waiting for a decision.
    #[must_use]
    pub fn pending(&self) -> Vec<ToolCallRecord> {
        let mut out: Vec<ToolCallRecord> = self
            .entries()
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
            .entries()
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
        self.entries()
            .get_mut(&id)
            .ok_or(ApprovalError::UnknownToolCall(id))?
            .decision_rx
            .take()
            .ok_or(ApprovalError::AlreadyAwaited(id))
    }

    /// Final authorization check, performed under the lock immediately before
    /// dispatch: the call must be `Approved` and not already executing.
    pub(crate) fn authorize_execution(
        &self,
        id: ToolCallId,
    ) -> Result<ToolCallRecord, ApprovalError> {
        let mut entries = self.entries();
        let entry = entries
            .get_mut(&id)
            .ok_or(ApprovalError::UnknownToolCall(id))?;
        if entry.record.approval != ToolApprovalState::Approved || entry.executing {
            return Err(ApprovalError::AlreadyDecided(id));
        }
        entry.executing = true;
        Ok(entry.record.clone())
    }

    /// Completes a call: stores `output`, removes it from the gate and returns
    /// the final record. A still-pending call is finalized as denied.
    pub(crate) fn finish(&self, id: ToolCallId, output: ToolCallOutput) -> Option<ToolCallRecord> {
        let mut entry = self.entries().remove(&id)?;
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

    /// Drops a call without producing output (caller cancelled).
    pub(crate) fn discard(&self, id: ToolCallId) {
        self.entries().remove(&id);
    }
}

/// Model-facing output for a denied call.
#[must_use]
pub fn denied_output(reason: &str) -> ToolCallOutput {
    ToolCallOutput {
        content: format!("User denied this tool call: {reason}"),
        is_error: true,
        structured_content: None,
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
}
