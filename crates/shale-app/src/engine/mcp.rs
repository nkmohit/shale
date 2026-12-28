use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use serde_json::Value;
use shale_core::mcp::{parse_scoped_tool_key, scoped_tool_key};
use shale_core::mcp_credentials::arg_credentials;
use shale_core::{
    AppPreferences, BUILTIN_WEB_SERVER_ID, ConversationId, CoreEvent, ElicitationId,
    ElicitationResponse, MAX_TOOL_IMAGE_BYTES_PER_MESSAGE, McpServerConfig, McpTransport, Message,
    MessageId, NotificationLevel, TextOrigin, TokenMeasurement, ToolApprovalState, ToolCallId,
    ToolCallOutput, ToolCallRecord, estimate_tool_schema_tokens, trim_tool_images,
};
use shale_mcp::{ApprovalError, BrowserLauncher, DEFAULT_CALL_TIMEOUT};
use shale_providers::{ChatRequest, sha256_hex};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use super::images::prepare_tool_output_images;
use super::knowledge::save_message_citations;
use super::preferences::ensure_preferences_loaded;
use super::secret_upgrade::SessionOnly;
use super::tool_scope::ToolScope;
use super::web_tools::WebTurn;
use super::web_tools::builtin_web_tool_specs;
use super::*;
use crate::system_activity::{RunningWorkGuard, ToolCallGuard};

/// Opens a URL in a browser. Defaults to the system browser.
#[derive(Clone)]
pub struct BrowserOpener(BrowserLauncher);

impl BrowserOpener {
    /// Uses `open` instead of the system browser. It runs on a blocking thread.
    pub fn new(open: impl Fn(&str) -> std::io::Result<()> + Send + Sync + 'static) -> Self {
        Self(Arc::new(open))
    }

    pub(super) fn launcher(&self) -> BrowserLauncher {
        Arc::clone(&self.0)
    }
}

impl Default for BrowserOpener {
    fn default() -> Self {
        // The URL has already been restricted to https (or loopback http). `open`
        // passes it to the launcher as data, never through a shell. On Windows
        // that needs its `shellexecute-on-windows` feature.
        Self::new(|url| open::that_detached(url))
    }
}

impl std::fmt::Debug for BrowserOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserOpener")
    }
}

pub(super) fn upsert_tool_call_record(list: &mut Vec<ToolCallRecord>, record: ToolCallRecord) {
    if let Some(slot) = list.iter_mut().find(|existing| existing.id == record.id) {
        *slot = record;
    } else {
        list.push(record);
    }
}

pub(super) async fn handle_delete_mcp_server(state: &Arc<EngineState>, server_id: String) {
    // First, because deleting the server must not succeed while a refresh token
    // stays in the keychain without anything left that names it.
    if let Err(err) = state.mcp.forget_sign_in(&server_id).await {
        state.emit_mcp_snapshot();
        state.notify(
            NotificationLevel::Error,
            "MCP Delete Failed",
            format!("Could not delete the sign-in of `{server_id}`: {err}"),
        );
        return;
    }
    state.invalidate_mcp_snapshot_secrets();
    let store = Arc::clone(&state.store);
    let sid = server_id.clone();
    let result = tokio::task::spawn_blocking(move || store.delete_mcp_server(&sid)).await;
    state.refresh_session_only_keys();
    match result {
        Ok(Ok(_)) => {
            state.begin_always_allow_revocation(&server_id);
            state.mcp.remove_server(&server_id).await;
            state.invalidate_mcp_snapshot_secrets();
            prune_saved_always_allow_for_server(state, &server_id).await;
            emit_paused_mcp_servers(state).await;
            state.emit_mcp_snapshot();
        }
        Ok(Err(err)) => {
            // Settings has already taken the server off its list.
            state.emit_mcp_snapshot();
            state.notify(
                NotificationLevel::Error,
                "MCP Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete mcp server panicked"),
    }
}

pub(super) struct RefusedToolCallParams<'a> {
    pub(super) provider_call_id: String,
    pub(super) server_id: String,
    pub(super) tool_name: String,
    pub(super) arguments: Value,
    pub(super) provider_state: Option<Value>,
    pub(super) round_span: (u32, usize, usize),
    pub(super) reason: &'a str,
}

fn build_refused_tool_call_record(params: RefusedToolCallParams<'_>) -> ToolCallRecord {
    let RefusedToolCallParams {
        provider_call_id,
        server_id,
        tool_name,
        arguments,
        provider_state,
        round_span,
        reason,
    } = params;
    let mut record = ToolCallRecord::pending(server_id, tool_name, arguments);
    record.provider_call_id = Some(provider_call_id);
    record.provider_state = provider_state;
    record.round_index = Some(round_span.0);
    record.round_content_start = Some(round_span.1);
    record.round_content_end = Some(round_span.2);
    record.approval = ToolApprovalState::Denied {
        reason: reason.to_owned(),
    };
    record.output = Some(ToolCallOutput {
        content: reason.to_owned(),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    });
    record.finished_at = Some(Utc::now());
    record
}

pub(super) async fn record_refused_tool_call(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    params: RefusedToolCallParams<'_>,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> ToolCallRecord {
    let record = build_refused_tool_call_record(params);
    assistant_msg.tool_calls.push(record.clone());
    persist_tool_calls(
        state,
        assistant_msg.conversation_id,
        assistant_msg.id,
        &assistant_msg.tool_calls,
        suppress_events,
        persist_lock,
    )
    .await;
    state.record_tool_call_and_emit(
        assistant_msg.conversation_id,
        assistant_msg.id,
        record.clone(),
        false,
    );
    record
}

fn reconcile_rejected_tool_decision(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    tool_call_id: shale_core::ToolCallId,
) {
    if let Some(current) = state.mcp.gate().get(tool_call_id) {
        if current.approval == ToolApprovalState::Pending {
            state.emit(CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call: current,
            });
        } else {
            state.emit(CoreEvent::ToolCallUpdated {
                conversation_id,
                message_id,
                tool_call: current,
            });
        }
        return;
    }

    if let Some(current) = state.active_tool_call(conversation_id, message_id, tool_call_id) {
        state.emit(CoreEvent::ToolCallUpdated {
            conversation_id,
            message_id,
            tool_call: current,
        });
        return;
    }

    if let Some(terminal) = state.terminal_message(conversation_id, message_id)
        && let Some(record) = terminal
            .tool_calls
            .into_iter()
            .find(|tc| tc.id == tool_call_id)
    {
        state.emit(CoreEvent::ToolCallUpdated {
            conversation_id,
            message_id,
            tool_call: record,
        });
        return;
    }

    // Absent from the gate and active/terminal memory (e.g., stale card from a
    // previous session or a call settled just before the command ran). Reload
    // off the command loop so the window reverts its optimistic flip.
    let s = Arc::clone(state);
    tokio::spawn(async move {
        let store = Arc::clone(&s.store);
        let loaded = tokio::task::spawn_blocking(move || store.get_message(message_id)).await;
        let Ok(Ok(msg)) = loaded else {
            return;
        };
        if msg.conversation_id != conversation_id || s.is_conversation_deleted(conversation_id) {
            return;
        }
        // Do not overwrite a newer live or terminal entry that appeared during the read.
        if s.mcp.gate().get(tool_call_id).is_some()
            || s.active_tool_call(conversation_id, message_id, tool_call_id)
                .is_some()
            || s.terminal_message(conversation_id, message_id).is_some()
        {
            return;
        }
        let Some(stored) = msg.tool_calls.into_iter().find(|tc| tc.id == tool_call_id) else {
            return;
        };
        s.emit(CoreEvent::ToolCallUpdated {
            conversation_id,
            message_id,
            tool_call: stored,
        });
    });
}

pub(super) fn dispatch_approve_tool_call(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    tool_call_id: shale_core::ToolCallId,
    always_allow: bool,
    shown_definition: Option<Value>,
) {
    if !always_allow {
        match state.mcp.approve(tool_call_id) {
            Ok(record) => {
                state.record_tool_call_and_emit(conversation_id, message_id, record, false);
            }
            Err(err) => {
                state.notify(
                    NotificationLevel::Warning,
                    "Tool Approval",
                    format!("Could not approve tool call: {err}"),
                );
                reconcile_rejected_tool_decision(state, conversation_id, message_id, tool_call_id);
            }
        }
        return;
    }

    // No live definition is `Null`, so a missing one is refused too.
    let shown = shown_definition.unwrap_or_default();
    let approved = {
        // Held across the grant check to keep lock order `pending_always_allow_revocations ->
        // servers -> gate` and avoid granting in memory while a revocation is in flight.
        let pending = state.pending_always_allow_revocations();
        state
            .mcp
            .approve_and_grant_always_allow_if(tool_call_id, &shown, |server_id, tool_name| {
                let key = scoped_tool_key(server_id, tool_name);
                parse_scoped_tool_key(&key).is_some()
                    && !is_always_allow_revocation_pending(&pending, &key)
            })
    };
    match approved {
        Ok((record, granted_in_memory)) => {
            let server_id = record.server_id.clone();
            let tool_name = record.tool_name.clone();
            state.record_tool_call_and_emit(conversation_id, message_id, record, false);
            let s = Arc::clone(state);
            state.enqueue_lane(LaneKey::Preferences, async move {
                handle_set_tool_always_allow_inner(
                    &s,
                    server_id,
                    tool_name,
                    true,
                    Some(shown),
                    granted_in_memory,
                )
                .await;
            });
        }
        Err(err) => {
            state.notify(
                NotificationLevel::Warning,
                "Tool Approval",
                format!("Could not approve and always allow tool call: {err}"),
            );
            // The window optimistically marked the card Approved before sending the command;
            // restore it to Pending or its settled state.
            reconcile_rejected_tool_decision(state, conversation_id, message_id, tool_call_id);
        }
    }
}

pub(super) fn dispatch_deny_tool_call(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    tool_call_id: shale_core::ToolCallId,
    reason: String,
) {
    match state.mcp.deny(tool_call_id, reason) {
        Ok(record) => {
            state.record_tool_call_and_emit(conversation_id, message_id, record, false);
        }
        Err(err) => {
            state.notify(
                NotificationLevel::Warning,
                "Tool Denial",
                format!("Could not deny tool call: {err}"),
            );
            reconcile_rejected_tool_decision(state, conversation_id, message_id, tool_call_id);
        }
    }
}

/// Passes the user's answer on to the waiting MCP server.
pub(super) fn dispatch_respond_to_elicitation(
    state: &Arc<EngineState>,
    elicitation_id: ElicitationId,
    response: ElicitationResponse,
) {
    if let Err(err) = state.mcp.elicitations().respond(elicitation_id, response) {
        state.notify(
            NotificationLevel::Warning,
            "MCP Request",
            format!("Your answer was not sent: {err}"),
        );
        // The UI removes the card as soon as it is answered. Bring it back if
        // the request is still waiting.
        state.emit_elicitations();
    }
}

pub(super) struct PendingWireToolCall {
    pub(super) provider_call_id: String,
    pub(super) wire_name: String,
    pub(super) arguments: Value,
    pub(super) provider_state: Option<Value>,
}

pub(super) struct ToolRoundContext<'a> {
    pub(super) conversation_id: ConversationId,
    pub(super) message_id: MessageId,
    pub(super) round_span: (u32, usize, usize),
    pub(super) chat_req: &'a ChatRequest,
    /// Origins of the outside text that the model had read when it made the calls,
    /// see [`TextOrigin::suspends_grants`].
    pub(super) outside_origins: &'a [TextOrigin],
    pub(super) tool_scope: &'a ToolScope,
    /// Built-in web tools for this turn, when the web search toggle is on.
    pub(super) web: Option<&'a WebTurn>,
    pub(super) cancel: &'a CancellationToken,
    pub(super) suppress_events: &'a AtomicBool,
    pub(super) persist_lock: &'a AsyncMutex<()>,
    pub(super) running: &'a RunningWorkGuard,
}

/// Cleans, checks and shrinks the images of a finished call, and tells the user about
/// those that cannot be used.
async fn prepare_result_images(
    state: &Arc<EngineState>,
    record: &mut ToolCallRecord,
    ctx: &ToolRoundContext<'_>,
) {
    let Some(output) = record
        .output
        .as_mut()
        .filter(|output| output.images().next().is_some())
    else {
        return;
    };
    let mut task_output = output.clone();
    let cancel = ctx.cancel.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        // A conversation can change provider, so stored images have to fit all of them.
        let limits = shale_providers::PORTABLE_IMAGE_LIMITS;
        let omitted = prepare_tool_output_images(&mut task_output, limits, &cancel);
        (task_output, omitted)
    })
    .await;
    let omitted = match prepared {
        Ok((prepared_output, omitted)) => {
            *output = prepared_output;
            omitted
        }
        Err(err) => {
            // An image that was not cleaned must be neither stored nor sent.
            tracing::error!(error = %err, "preparing tool images failed");
            let reason = "it could not be processed".to_owned();
            output.remove_images();
            output
                .content
                .push_str(&format!("\n[images removed: {reason}]"));
            vec![reason]
        }
    };
    if !ctx.cancel.is_cancelled() && !ctx.suppress_events.load(Ordering::SeqCst) {
        let omitted: Vec<String> = omitted
            .into_iter()
            .map(|reason| format!("Image from `{}` was not kept: {reason}", record.tool_name))
            .collect();
        state.notify_images_not_sent(&omitted);
    }
}

/// Maximum number of approved tool calls executed concurrently within one round.
pub(super) const MAX_PARALLEL_TOOL_CALLS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActivityPhase {
    Idle,
    Waiting,
    Running,
}

/// Coordinates the turn's single [`RunningWorkGuard`] across concurrent tool
/// calls so system sleep stays allowed while all open calls await the user, and
/// stays inhibited whenever at least one call is executing.
struct RoundActivity<'a> {
    running_guard: &'a RunningWorkGuard,
    phase_guard: Option<ToolCallGuard<'a>>,
    phase: ActivityPhase,
    running_count: usize,
    waiting_count: usize,
}

impl<'a> RoundActivity<'a> {
    fn new(running_guard: &'a RunningWorkGuard, waiting_count: usize) -> Self {
        let mut this = Self {
            running_guard,
            phase_guard: None,
            phase: ActivityPhase::Idle,
            running_count: 0,
            waiting_count,
        };
        this.sync();
        this
    }

    fn sync(&mut self) {
        let desired = if self.running_count > 0 {
            ActivityPhase::Running
        } else if self.waiting_count > 0 {
            ActivityPhase::Waiting
        } else {
            ActivityPhase::Idle
        };
        if desired == self.phase {
            return;
        }
        match desired {
            ActivityPhase::Running => match &self.phase_guard {
                Some(guard) => guard.started(),
                None => self.phase_guard = Some(self.running_guard.tool_call(false)),
            },
            ActivityPhase::Waiting => {
                // Drop any prior guard so `tool_call(true)` transitions into
                // `WaitingForUser` with a fresh wait start timestamp.
                self.phase_guard = None;
                self.phase_guard = Some(self.running_guard.tool_call(true));
            }
            ActivityPhase::Idle => {
                self.phase_guard = None;
            }
        }
        self.phase = desired;
    }

    fn note_started(&mut self, was_waiting: bool) {
        if was_waiting {
            self.waiting_count = self.waiting_count.saturating_sub(1);
        }
        self.running_count = self.running_count.saturating_add(1);
        self.sync();
    }

    fn note_waiting(&mut self) {
        self.waiting_count = self.waiting_count.saturating_add(1);
        self.sync();
    }

    fn note_finished(&mut self, was_started: bool, was_waiting: bool) {
        if was_started {
            self.running_count = self.running_count.saturating_sub(1);
        } else if was_waiting {
            self.waiting_count = self.waiting_count.saturating_sub(1);
        }
        self.sync();
    }
}

struct ActiveSlotMeta<'a> {
    round_pos: usize,
    msg_idx: usize,
    tc_id: ToolCallId,
    server_id: String,
    builtin_web: Option<&'a WebTurn>,
}

struct CallOutcome {
    slot_idx: usize,
    was_waiting: bool,
    started: bool,
    result: Result<ToolCallRecord, ApprovalError>,
}

/// Waits for approval, acquires an execution slot once approved, then runs the
/// call on its MCP server or, for a built-in web tool, in-process. Calls
/// `on_authorized` when the tool is cleared and about to run.
async fn await_and_execute_tool(
    state: &EngineState,
    ctx: &ToolRoundContext<'_>,
    concurrency: &Semaphore,
    tool_call_id: ToolCallId,
    server_id: &str,
    builtin_web: Option<&WebTurn>,
    on_authorized: impl FnOnce(),
) -> Result<ToolCallRecord, ApprovalError> {
    match builtin_web {
        Some(web) => {
            state
                .mcp
                .await_and_execute_builtin_with_limit(
                    tool_call_id,
                    DEFAULT_CALL_TIMEOUT,
                    concurrency,
                    |record| {
                        on_authorized();
                        web.execute(state, record, ctx.suppress_events)
                    },
                )
                .await
        }
        None => {
            // Approval can take minutes, and the preset may have been edited since the
            // tools were offered, so its bindings are checked again once approved.
            let scope_check = ctx.tool_scope.check_call(state, server_id);
            state
                .mcp
                .await_and_execute_if_with_limit(
                    tool_call_id,
                    DEFAULT_CALL_TIMEOUT,
                    concurrency,
                    scope_check,
                    on_authorized,
                )
                .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_round_slot(
    state: &EngineState,
    ctx: &ToolRoundContext<'_>,
    concurrency: &Semaphore,
    activity: &Mutex<RoundActivity<'_>>,
    slot_idx: usize,
    tc_id: ToolCallId,
    server_id: &str,
    builtin_web: Option<&WebTurn>,
    was_waiting: bool,
) -> CallOutcome {
    let started = AtomicBool::new(false);
    let result = await_and_execute_tool(
        state,
        ctx,
        concurrency,
        tc_id,
        server_id,
        builtin_web,
        || {
            started.store(true, Ordering::SeqCst);
            if let Ok(mut act) = activity.lock() {
                act.note_started(was_waiting);
            }
        },
    )
    .await;
    CallOutcome {
        slot_idx,
        was_waiting,
        started: started.load(Ordering::SeqCst),
        result,
    }
}

async fn cancel_unstarted_registered_calls(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    active_slots: &[ActiveSlotMeta<'_>],
    round_records: &mut [Option<ToolCallRecord>],
    to_emit: &[(usize, bool)],
    ctx: &ToolRoundContext<'_>,
) {
    for slot in active_slots {
        let _ = state.mcp.deny(slot.tc_id, "generation stopped");
        state.mcp.discard_unstarted(slot.tc_id);
        let stopped = generation_stopped_record(&assistant_msg.tool_calls[slot.msg_idx]);
        assistant_msg.tool_calls[slot.msg_idx] = stopped.clone();
        round_records[slot.round_pos] = Some(stopped);
    }
    if !to_emit.is_empty() {
        persist_tool_calls(
            state,
            ctx.conversation_id,
            ctx.message_id,
            &assistant_msg.tool_calls,
            ctx.suppress_events,
            ctx.persist_lock,
        )
        .await;
        for &(msg_idx, _) in to_emit {
            state.record_tool_call_and_emit(
                ctx.conversation_id,
                ctx.message_id,
                assistant_msg.tool_calls[msg_idx].clone(),
                false,
            );
        }
    }
}

/// Executes requested MCP and built-in tool calls for one assistant round behind the
/// explicit Pending -> Approved/Denied approval gate.
///
/// All calls of the round are registered, persisted, and emitted together before
/// any call is polled for execution, so the user sees every call in the round
/// before deciding. Approved calls then run concurrently (up to
/// [`MAX_PARALLEL_TOOL_CALLS`]) and are returned in original wire order.
pub(super) async fn execute_round_tool_calls(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    pending_calls: Vec<PendingWireToolCall>,
    ctx: &ToolRoundContext<'_>,
) -> Vec<ToolCallRecord> {
    let conversation_id = ctx.conversation_id;
    let message_id = ctx.message_id;
    let (round_index, round_content_start, round_content_end) = ctx.round_span;
    let call_count = pending_calls.len();
    let mut round_records: Vec<Option<ToolCallRecord>> = vec![None; call_count];
    let mut active_slots: Vec<ActiveSlotMeta<'_>> = Vec::new();
    let mut initial_waiting: Vec<bool> = Vec::new();
    let mut to_emit: Vec<(usize, bool)> = Vec::with_capacity(call_count);

    // Phase 1: Register every call in wire order before executing any call.
    for (round_pos, call) in pending_calls.into_iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            break;
        }
        let PendingWireToolCall {
            provider_call_id,
            wire_name,
            arguments,
            provider_state,
        } = call;

        if !arguments.is_object() {
            let (server_id, tool_name) = match ctx.chat_req.resolve_tool(&wire_name) {
                Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
                None => ("unknown".to_owned(), wire_name),
            };
            let refused = build_refused_tool_call_record(RefusedToolCallParams {
                provider_call_id,
                server_id,
                tool_name,
                arguments,
                provider_state,
                round_span: ctx.round_span,
                reason: INVALID_TOOL_ARGUMENTS_REASON,
            });
            let msg_idx = assistant_msg.tool_calls.len();
            assistant_msg.tool_calls.push(refused.clone());
            round_records[round_pos] = Some(refused);
            to_emit.push((msg_idx, false));
            continue;
        }

        let Some(tool_ref) = ctx.chat_req.resolve_tool(&wire_name) else {
            let mut failed = ToolCallRecord::pending("unknown", wire_name.clone(), arguments);
            failed.provider_call_id = Some(provider_call_id);
            failed.provider_state = provider_state;
            failed.round_index = Some(round_index);
            failed.round_content_start = Some(round_content_start);
            failed.round_content_end = Some(round_content_end);
            failed.approval = ToolApprovalState::Denied {
                reason: format!("unknown tool `{wire_name}`"),
            };
            failed.output = Some(ToolCallOutput {
                content: format!("Error: unknown tool `{wire_name}`"),
                is_error: true,
                structured_content: None,
                parts: Vec::new(),
            });
            failed.finished_at = Some(Utc::now());
            let msg_idx = assistant_msg.tool_calls.len();
            assistant_msg.tool_calls.push(failed.clone());
            round_records[round_pos] = Some(failed);
            to_emit.push((msg_idx, false));
            continue;
        };

        let builtin_web = ctx
            .web
            .filter(|_| tool_ref.server_id == BUILTIN_WEB_SERVER_ID);
        let mut record = ToolCallRecord::pending(
            tool_ref.server_id.clone(),
            tool_ref.tool_name.clone(),
            arguments,
        );
        record.provider_call_id = Some(provider_call_id);
        record.provider_state = provider_state;
        record.round_index = Some(round_index);
        record.round_content_start = Some(round_content_start);
        record.round_content_end = Some(round_content_end);
        record.destination = builtin_web.and_then(|web| web.destination(&record.tool_name));

        settle_saved_always_allow_for_tool(state, &record.server_id, &record.tool_name).await;
        if ctx.cancel.is_cancelled() {
            break;
        }
        match state.mcp.request_approval_beside_outside_text(
            conversation_id,
            record.clone(),
            ctx.outside_origins,
        ) {
            Ok(tc_id) => {
                let registered = state.mcp.gate().get(tc_id);
                let auto_approved = registered
                    .as_ref()
                    .is_some_and(|r| r.approval == ToolApprovalState::Approved);
                if auto_approved {
                    record.approval = ToolApprovalState::Approved;
                    record.auto_approved = true;
                }
                if let Some(registered) = registered {
                    record.grant_suspended_by = registered.grant_suspended_by;
                }
                let msg_idx = assistant_msg.tool_calls.len();
                assistant_msg.tool_calls.push(record);
                active_slots.push(ActiveSlotMeta {
                    round_pos,
                    msg_idx,
                    tc_id,
                    server_id: tool_ref.server_id.clone(),
                    builtin_web,
                });
                initial_waiting.push(!auto_approved);
                to_emit.push((msg_idx, !auto_approved));
            }
            Err(err) => {
                record.approval = ToolApprovalState::Denied {
                    reason: err.to_string(),
                };
                record.output = Some(ToolCallOutput {
                    content: format!("Tool call rejected: {err}"),
                    is_error: true,
                    structured_content: None,
                    parts: Vec::new(),
                });
                record.finished_at = Some(Utc::now());
                let msg_idx = assistant_msg.tool_calls.len();
                assistant_msg.tool_calls.push(record.clone());
                round_records[round_pos] = Some(record);
                to_emit.push((msg_idx, false));
            }
        }
    }

    if ctx.cancel.is_cancelled() {
        cancel_unstarted_registered_calls(
            state,
            assistant_msg,
            &active_slots,
            &mut round_records,
            &to_emit,
            ctx,
        )
        .await;
        return round_records.into_iter().flatten().collect();
    }

    if !to_emit.is_empty() {
        persist_tool_calls(
            state,
            conversation_id,
            message_id,
            &assistant_msg.tool_calls,
            ctx.suppress_events,
            ctx.persist_lock,
        )
        .await;
    }

    // Stop can land during the persist above. Checking before emitting approval
    // cards or entering `select!` keeps auto-approved calls off the wire: an
    // unbiased select could poll `await_and_execute` first and dispatch
    // `tools/call` after Stop.
    if ctx.cancel.is_cancelled() {
        cancel_unstarted_registered_calls(
            state,
            assistant_msg,
            &active_slots,
            &mut round_records,
            &to_emit,
            ctx,
        )
        .await;
        return round_records.into_iter().flatten().collect();
    }

    for &(msg_idx, is_approval_request) in &to_emit {
        state.record_tool_call_and_emit(
            conversation_id,
            message_id,
            assistant_msg.tool_calls[msg_idx].clone(),
            is_approval_request,
        );
    }

    if active_slots.is_empty() {
        return round_records.into_iter().flatten().collect();
    }

    // Phase 2: Await decisions and execute approved calls concurrently up to
    // `MAX_PARALLEL_TOOL_CALLS`, recording completions as they arrive while
    // keeping `round_records` in original wire order.
    let concurrency = Semaphore::new(MAX_PARALLEL_TOOL_CALLS);
    let activity = Mutex::new(RoundActivity::new(
        ctx.running,
        initial_waiting.iter().filter(|&&w| w).count(),
    ));
    let mut slot_done = vec![false; active_slots.len()];
    let mut in_flight = FuturesUnordered::new();
    for (slot_idx, meta) in active_slots.iter().enumerate() {
        in_flight.push(run_round_slot(
            state,
            ctx,
            &concurrency,
            &activity,
            slot_idx,
            meta.tc_id,
            &meta.server_id,
            meta.builtin_web,
            initial_waiting[slot_idx],
        ));
    }

    let cancelled = loop {
        if in_flight.is_empty() || ctx.cancel.is_cancelled() {
            break ctx.cancel.is_cancelled();
        }
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => break true,
            next = in_flight.next() => match next {
                Some(outcome) => outcome,
                None => break false,
            },
        };
        let meta = &active_slots[outcome.slot_idx];
        let mut completed = match outcome.result {
            Ok(finished) => finished,
            // The user turned "Always allow" off during the persist above (or
            // while waiting for an execution slot). The call was not sent, so ask.
            Err(ApprovalError::GrantWithdrawn(_)) => {
                if let Ok(mut act) = activity.lock() {
                    act.note_waiting();
                }
                let asking = &mut assistant_msg.tool_calls[meta.msg_idx];
                asking.approval = ToolApprovalState::Pending;
                asking.auto_approved = false;
                let asking = asking.clone();
                persist_tool_calls(
                    state,
                    conversation_id,
                    message_id,
                    &assistant_msg.tool_calls,
                    ctx.suppress_events,
                    ctx.persist_lock,
                )
                .await;
                if ctx.cancel.is_cancelled() {
                    break true;
                }
                state.record_tool_call_and_emit(conversation_id, message_id, asking, true);
                in_flight.push(run_round_slot(
                    state,
                    ctx,
                    &concurrency,
                    &activity,
                    outcome.slot_idx,
                    meta.tc_id,
                    &meta.server_id,
                    meta.builtin_web,
                    true,
                ));
                continue;
            }
            Err(err) => {
                let mut err_rec = assistant_msg.tool_calls[meta.msg_idx].clone();
                err_rec.output = Some(ToolCallOutput {
                    content: format!("Tool execution failed: {err}"),
                    is_error: true,
                    structured_content: None,
                    parts: Vec::new(),
                });
                err_rec.finished_at = Some(Utc::now());
                err_rec
            }
        };

        if let Ok(mut act) = activity.lock() {
            act.note_finished(outcome.started, outcome.was_waiting);
        }

        // Before the record is stored, shown or sent.
        prepare_result_images(state, &mut completed, ctx).await;
        if let Some(web) = ctx.web
            && web.add_pages_to(assistant_msg)
        {
            save_message_citations(state, assistant_msg, ctx.suppress_events, ctx.persist_lock)
                .await;
        }
        assistant_msg.tool_calls[meta.msg_idx] = completed.clone();
        let trimmed = trim_tool_images(
            &mut assistant_msg.tool_calls,
            MAX_TOOL_IMAGE_BYTES_PER_MESSAGE,
        );
        persist_tool_calls(
            state,
            conversation_id,
            message_id,
            &assistant_msg.tool_calls,
            ctx.suppress_events,
            ctx.persist_lock,
        )
        .await;
        state.record_tool_call_and_emit(
            conversation_id,
            message_id,
            assistant_msg.tool_calls[meta.msg_idx].clone(),
            false,
        );
        // Older calls that lost their images must match what was stored.
        for older in trimmed.into_iter().filter(|&older| older != meta.msg_idx) {
            state.record_tool_call_and_emit(
                conversation_id,
                message_id,
                assistant_msg.tool_calls[older].clone(),
                false,
            );
        }
        round_records[meta.round_pos] = Some(completed);
        slot_done[outcome.slot_idx] = true;
    };

    // Dropping `in_flight` runs `DiscardOnDrop` on every unfinished call:
    // dispatched calls notify the server and stash a `Cancelled` record, while
    // pending or slot-waiting calls are discarded without contacting the server.
    drop(in_flight);

    if cancelled {
        let mut finalized_indices = Vec::new();
        for (slot_idx, meta) in active_slots.iter().enumerate() {
            if slot_done[slot_idx] {
                continue;
            }
            let record =
                if let Some(cancelled_rec) = state.mcp.take_cancelled_after_start(meta.tc_id) {
                    cancelled_rec
                } else {
                    let _ = state.mcp.deny(meta.tc_id, "generation stopped");
                    state.mcp.discard_unstarted(meta.tc_id);
                    generation_stopped_record(&assistant_msg.tool_calls[meta.msg_idx])
                };
            assistant_msg.tool_calls[meta.msg_idx] = record.clone();
            round_records[meta.round_pos] = Some(record);
            slot_done[slot_idx] = true;
            finalized_indices.push(meta.msg_idx);
        }
        if !finalized_indices.is_empty() {
            persist_tool_calls(
                state,
                conversation_id,
                message_id,
                &assistant_msg.tool_calls,
                ctx.suppress_events,
                ctx.persist_lock,
            )
            .await;
            for msg_idx in finalized_indices {
                state.record_tool_call_and_emit(
                    conversation_id,
                    message_id,
                    assistant_msg.tool_calls[msg_idx].clone(),
                    false,
                );
            }
        }
    }

    round_records.into_iter().flatten().collect()
}

pub(super) static TOOL_PERSIST_PAUSE: LazyLock<Mutex<HashSet<ConversationId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) fn tool_persist_pause_armed(conversation_id: ConversationId) -> bool {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(&conversation_id)
}

/// After a tool-call row is written, hold that persist for a short window.
///
/// Lets a test deliver Stop after the row is visible and before
/// `await_and_execute` is polled. Production never arms this.
pub fn pause_after_tool_persist(conversation_id: ConversationId) {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(conversation_id);
}

/// Clears [`pause_after_tool_persist`] for one conversation.
pub fn clear_pause_after_tool_persist(conversation_id: ConversationId) {
    TOOL_PERSIST_PAUSE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&conversation_id);
}

pub(super) fn generation_stopped_record(record: &ToolCallRecord) -> ToolCallRecord {
    let mut stopped = record.clone();
    stopped.approval = ToolApprovalState::Denied {
        reason: "generation stopped".into(),
    };
    stopped.output = Some(ToolCallOutput {
        content: "Generation stopped by user.".into(),
        is_error: true,
        structured_content: None,
        parts: Vec::new(),
    });
    stopped.finished_at = Some(Utc::now());
    stopped
}

pub(super) async fn persist_tool_calls(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    message_id: MessageId,
    tool_calls: &[ToolCallRecord],
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let store = Arc::clone(&state.store);
    let owned = tool_calls.to_vec();
    match tokio::task::spawn_blocking(move || store.update_message_tool_calls(message_id, &owned))
        .await
    {
        Ok(Ok(())) => {
            state.update_cached_message_tool_calls(conversation_id, message_id, tool_calls);
            if tool_persist_pause_armed(conversation_id) {
                // Tests Stop during this await, after the row is visible and
                // before the caller enters `select!`.
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist tool call state", err);
        }
        Err(err) => {
            state.report_persistence_error("Tool call persistence task failed", err);
        }
    }
}

/// Persisted `Always allow` keys with what each one was approved for.
#[derive(Debug, Clone, Default)]
pub(super) struct SavedAlwaysAllow {
    keys: Vec<String>,
    /// Missing for keys saved before fingerprints existed. Such a key can never
    /// be matched to a live tool, so it does not grant anything.
    fingerprints: BTreeMap<String, String>,
    /// Keys withdrawn here whose removal has not reached the disk yet. A failed
    /// write leaves the old entry there, so later writes must drop it instead of
    /// reading the grant back in.
    unsaved_withdrawals: HashSet<String>,
    /// Keys in the preferences that were last read from or written to disk.
    stored_keys: HashSet<String>,
}

impl SavedAlwaysAllow {
    pub(super) fn from_preferences(preferences: &AppPreferences) -> Self {
        Self {
            keys: preferences.always_allow_tools.clone(),
            fingerprints: preferences.always_allow_schema_fingerprints.clone(),
            unsaved_withdrawals: HashSet::new(),
            stored_keys: preferences.always_allow_tools.iter().cloned().collect(),
        }
    }

    /// Withdrawn keys that are still on disk, sorted. A restart brings them back
    /// unless a later write succeeds.
    fn unsaved_revocations(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .unsaved_withdrawals
            .intersection(&self.stored_keys)
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    fn record_grant(&mut self, key: &str, fingerprint: String) {
        self.unsaved_withdrawals.remove(key);
        if !self.keys.iter().any(|saved| saved == key) {
            self.keys.push(key.to_owned());
        }
        self.fingerprints.insert(key.to_owned(), fingerprint);
    }

    fn withdraw(&mut self, key: &str) {
        self.keys.retain(|saved| saved != key);
        self.fingerprints.remove(key);
        self.unsaved_withdrawals.insert(key.to_owned());
    }
}

/// SHA-256 of a [`shale_core::McpToolSpec::saved_grant_binding`] serialized with
/// object keys in sorted order.
///
/// `serde_json` keeps the key order the server sent, and a server may list the
/// same properties in a different order after a restart, so keys are sorted to
/// agree with the order-insensitive comparison in the approval gate. Array order
/// stays significant there and here.
pub(super) fn saved_grant_fingerprint(binding: &Value) -> String {
    fn with_sorted_keys(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_by_key(|(key, _)| *key);
                Value::Object(
                    entries
                        .into_iter()
                        .map(|(key, child)| (key.clone(), with_sorted_keys(child)))
                        .collect(),
                )
            }
            Value::Array(items) => Value::Array(items.iter().map(with_sorted_keys).collect()),
            scalar => scalar.clone(),
        }
    }
    sha256_hex(with_sorted_keys(binding).to_string().as_bytes())
}

/// Writes the pending withdrawals, plus `granted` as a key with its
/// fingerprint, to the saved preferences. Returns the preferences on disk, with
/// the web search settings that are in effect.
/// The voice settings the user chose are written too, so an older endpoint does not
/// come back after a restart.
///
/// Must run on the preferences lane, like every change to the saved grants. A
/// save that is in progress would otherwise adopt its older list afterwards and
/// bring a withdrawn grant back.
///
/// On failure nothing on disk changed and the withdrawals stay pending for the
/// next write. The caller decides what that means for a new grant.
async fn write_always_allow_change(
    state: &Arc<EngineState>,
    granted: Option<(String, String)>,
) -> Result<AppPreferences, String> {
    let withdrawals = state.saved_always_allow().unsaved_withdrawals;
    // The stored voice settings are older if saving the user's last choice failed. Before the
    // load there is no choice yet.
    let voice = state
        .preferences_loaded
        .load(Ordering::SeqCst)
        .then(|| state.chosen_voice_settings());
    let store = Arc::clone(&state.store);
    let mut preferences = tokio::task::spawn_blocking(move || {
        // Removes duplicate keys as well, and fingerprints of keys no longer listed.
        store.update_preferences(|prefs| {
            prefs
                .always_allow_tools
                .retain(|key| !withdrawals.contains(key));
            if let Some((key, fingerprint)) = granted {
                prefs.always_allow_tools.push(key.clone());
                prefs
                    .always_allow_schema_fingerprints
                    .insert(key, fingerprint);
            }
            if let Some(voice) = voice {
                prefs.voice = voice;
            }
            Ok(())
        })
    })
    .await
    .map_err(|err| err.to_string())?
    .map_err(|err| err.to_string())?;

    if let Ok(mut saved) = state.saved_always_allow.lock() {
        *saved = SavedAlwaysAllow::from_preferences(&preferences);
    }
    // A later change may still be waiting for its save.
    state.cache_saved_preferences(&mut preferences);
    Ok(preferences)
}

/// Drops the entries selected by `is_removed` from the saved `Always allow` list
/// in memory and on disk, then tells the UI. Does nothing when none match.
async fn prune_saved_always_allow(state: &Arc<EngineState>, is_removed: impl Fn(&str) -> bool) {
    let removed_any = state.saved_always_allow.lock().is_ok_and(|mut saved| {
        let removed: Vec<String> = saved
            .keys
            .iter()
            .filter(|key| is_removed(key))
            .cloned()
            .collect();
        for key in &removed {
            saved.withdraw(key);
        }
        !removed.is_empty()
    });
    if !removed_any {
        return;
    }

    // The UI must stop treating the tool as allowed even when the write failed.
    // The entry left on disk is removed by the next successful write, or checked
    // again on the next start.
    let preferences = match write_always_allow_change(state, None).await {
        Ok(preferences) => preferences,
        Err(err) => {
            state.report_persistence_error("Failed to persist always-allow removal", err);
            state.show_last_known_preferences();
            return;
        }
    };
    state.emit_preferences(preferences);
}

/// Runs `work` on the preferences lane, so that it cannot interleave with a
/// preferences save or a new grant, and waits until it is finished.
///
/// Must not be called from that lane, which would wait for itself.
async fn run_on_preferences_lane(
    state: &Arc<EngineState>,
    work: impl Future<Output = ()> + Send + 'static,
) {
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    state.enqueue_lane(LaneKey::Preferences, async move {
        work.await;
        let _ = done_tx.send(());
    });
    // An error means that the engine is shutting down and dropped the task.
    let _ = done_rx.await;
}

/// Withdraws every grant for a server that was edited, deleted or imported.
/// Resolves once that is finished.
///
/// The caller announces it with [`EngineState::begin_always_allow_revocation`]
/// before it changes the server. Older work on the lane could otherwise restore a
/// grant if another task reconnects the server before this has its turn.
pub(super) async fn prune_saved_always_allow_for_server(state: &Arc<EngineState>, server_id: &str) {
    let lane_state = Arc::clone(state);
    let server_id = server_id.to_owned();
    run_on_preferences_lane(state, async move {
        prune_saved_always_allow(&lane_state, |key| {
            parse_scoped_tool_key(key).is_some_and(|(sid, _)| sid == server_id)
        })
        .await;
        lane_state.finish_always_allow_revocation(&server_id);
    })
    .await;
}

/// Re-applies saved grants whose tool and server are still the approved ones.
/// Prunes the others and tells the user. Resolves once that is finished.
pub(super) async fn reconcile_saved_always_allow(state: &Arc<EngineState>) {
    let lane_state = Arc::clone(state);
    run_on_preferences_lane(state, async move {
        let saved = lane_state.saved_always_allow();
        let stale = lane_state.restore_verified_always_allow(&saved);
        prune_saved_always_allow(&lane_state, |key| stale.contains(key)).await;
        lane_state.notify_stale_always_allow(&stale);
    })
    .await;
}

/// Settles the saved grant for one tool before its approval is requested.
///
/// A saved key without an active grant, for example just after a reconnect, is
/// either restored, so that the call can run, or withdrawn, so that no window
/// still shows the tool as allowed while Shale asks. Costs a few map lookups when
/// there is nothing to settle, or when the user has just revoked the grant.
pub(super) async fn settle_saved_always_allow_for_tool(
    state: &Arc<EngineState>,
    server_id: &str,
    tool_name: &str,
) {
    let key = scoped_tool_key(server_id, tool_name);
    let is_saved = state
        .saved_always_allow
        .lock()
        .is_ok_and(|saved| saved.keys.contains(&key));
    if is_saved
        && !state.mcp.is_always_allowed(server_id, tool_name)
        && !is_always_allow_revocation_pending(&state.pending_always_allow_revocations(), &key)
    {
        reconcile_saved_always_allow(state).await;
    }
}

/// Returns whether the tool behind a scoped key, or its whole server, is waiting
/// for a withdrawal to finish.
fn is_always_allow_revocation_pending(pending: &HashMap<String, usize>, key: &str) -> bool {
    pending.contains_key(key)
        || parse_scoped_tool_key(key).is_some_and(|(server_id, _)| pending.contains_key(server_id))
}

/// Queues a change to one tool's `Always allow` grant.
///
/// A revocation takes effect before this returns. Its turn on the preferences
/// lane can come much later, behind other writes, and until then nothing on that
/// lane can grant the tool again, not even a save with an older list.
pub(super) fn dispatch_set_tool_always_allow(
    state: &Arc<EngineState>,
    server_id: String,
    tool_name: String,
    allowed: bool,
    shown_definition: Option<Value>,
) {
    let revoked_key = (!allowed).then(|| scoped_tool_key(&server_id, &tool_name));
    if let Some(key) = &revoked_key {
        state.begin_always_allow_revocation(key);
        state.mcp.revoke_always_allow(&server_id, &tool_name);
        state.emit_always_allow();
    }
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::Preferences, async move {
        handle_set_tool_always_allow(&s, server_id, tool_name, allowed, shown_definition).await;
        if let Some(key) = revoked_key {
            s.finish_always_allow_revocation(&key);
        }
    });
}

/// Queues the removal of every `Always allow` grant of one server. Like a single
/// revocation, it takes effect before this returns.
pub(super) fn dispatch_revoke_server_always_allow(state: &Arc<EngineState>, server_id: String) {
    state.begin_always_allow_revocation(&server_id);
    state.mcp.revoke_always_allow_for_server(&server_id);
    state.emit_always_allow();
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::Preferences, async move {
        handle_revoke_server_always_allow(&s, &server_id).await;
        s.finish_always_allow_revocation(&server_id);
    });
}

/// Must run on the preferences lane, see [`write_always_allow_change`].
pub(super) async fn handle_revoke_server_always_allow(state: &Arc<EngineState>, server_id: &str) {
    for key in state.held_always_allow_keys() {
        if parse_scoped_tool_key(&key).is_some_and(|(id, _)| id == server_id) {
            state.withdraw_always_allow(&key);
        }
    }
    // Also written when nothing was held: a removal that could not be saved
    // before is still pending, and this is how the user tries it again.
    let preferences = match write_always_allow_change(state, None).await {
        Ok(preferences) => preferences,
        Err(err) => {
            tracing::error!(error = %err, "failed to persist always-allow revocation");
            state.notify(
                NotificationLevel::Error,
                "Always-Allow Change Not Saved",
                format!(
                    "\"Always allow\" for the tools of `{server_id}` is off for now, but the \
                     change could not be saved. The tools may be allowed again after a restart: \
                     {err}"
                ),
            );
            state.preferences_with_saved_always_allow()
        }
    };
    state.emit_preferences(preferences);
}

pub(super) async fn handle_set_tool_always_allow(
    state: &Arc<EngineState>,
    server_id: String,
    tool_name: String,
    allowed: bool,
    shown_definition: Option<Value>,
) {
    handle_set_tool_always_allow_inner(
        state,
        server_id,
        tool_name,
        allowed,
        shown_definition,
        false,
    )
    .await;
}

async fn handle_set_tool_always_allow_inner(
    state: &Arc<EngineState>,
    server_id: String,
    tool_name: String,
    allowed: bool,
    shown_definition: Option<Value>,
    revoke_new_grant_on_err: bool,
) {
    let canonical = scoped_tool_key(&server_id, &tool_name);
    if parse_scoped_tool_key(&canonical).is_none() {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Tool Scope",
            "Always-allow permissions require a valid (server_id, tool_name) scope.",
        );
        return;
    }

    // The windows are sent the stored preferences below, and take them for the loaded ones.
    ensure_preferences_loaded(state).await;
    // Memory changes before the write. A request that arrives meanwhile then sees
    // the user's latest decision, and a tool that changes meanwhile is noticed as
    // a drifted grant.
    let granted = if allowed {
        let grant = {
            // Held so that a revocation cannot arrive between check and grant.
            let pending = state.pending_always_allow_revocations();
            if is_always_allow_revocation_pending(&pending, &canonical) {
                None
            } else {
                // No live definition is `Null`, so a missing one is refused too.
                let shown_definition = shown_definition.unwrap_or_default();
                Some(
                    state
                        .mcp
                        .grant_always_allow(&server_id, &tool_name, &shown_definition),
                )
            }
        };
        let Some(grant) = grant else {
            // The user has revoked it, or changed the server, since. That change
            // is still in line and saves the result.
            state.show_last_known_preferences();
            return;
        };
        match grant {
            Ok(binding) => {
                let fingerprint = saved_grant_fingerprint(&binding);
                if let Ok(mut saved) = state.saved_always_allow.lock() {
                    saved.record_grant(&canonical, fingerprint.clone());
                }
                // Calls run without asking from here on, so windows must not show
                // "Ask" while the write is still going on.
                state.emit_always_allow();
                Some((canonical.clone(), fingerprint))
            }
            Err(err) => {
                if revoke_new_grant_on_err && !state.saved_always_allow().keys.contains(&canonical)
                {
                    state.mcp.revoke_always_allow(&server_id, &tool_name);
                }
                state.notify(
                    NotificationLevel::Warning,
                    "Always-Allow Update Failed",
                    format!("Could not update permission for `{server_id}/{tool_name}`: {err}"),
                );
                // The window already shows the tool as allowed. Put it back to what
                // is really granted.
                state.show_last_known_preferences();
                return;
            }
        }
    } else {
        state.withdraw_always_allow(&canonical);
        None
    };

    let preferences = match write_always_allow_change(state, granted).await {
        Ok(preferences) => preferences,
        Err(err) => {
            // Without a saved decision the tool has to ask, so a grant that could
            // not be saved is taken back. A revocation is already in effect.
            state.withdraw_always_allow(&canonical);
            tracing::error!(error = %err, allowed, "failed to persist always-allow change");
            let outcome = if allowed {
                "was not turned on because it could not be saved. Shale will keep asking"
            } else {
                "is off for now, but the change could not be saved. The tool may be \
                 allowed again after a restart"
            };
            state.notify(
                NotificationLevel::Error,
                "Always-Allow Change Not Saved",
                format!("\"Always allow\" for `{server_id}/{tool_name}` {outcome}: {err}"),
            );
            state.show_last_known_preferences();
            return;
        }
    };
    state.emit_preferences(preferences);
}

/// Warns when `server` passes a credential on its command line. The keychain
/// protects the stored copy, but not the argument list of a running process.
pub(super) fn notify_argument_credentials(state: &EngineState, server: &McpServerConfig) {
    if let McpTransport::Stdio { args, .. } = &server.transport
        && !arg_credentials(args).is_empty()
    {
        state.notify(
            NotificationLevel::Warning,
            "MCP Credential in Arguments",
            format!(
                "`{}` receives a credential as a command-line argument, which other processes on this computer can read while it runs. Use an environment variable instead if the server supports one.",
                server.name
            ),
        );
    }
}

pub(super) async fn handle_save_mcp_server(state: &Arc<EngineState>, config: McpServerConfig) {
    let store = Arc::clone(&state.store);
    let server_id = config.id.clone();
    let name = config.name.clone();
    let cfg_for_store = config;
    let result = tokio::task::spawn_blocking(move || {
        store.upsert_mcp_server(&cfg_for_store)?;
        // Read after the write, so that a switch to the keychain meanwhile counts.
        let session_only = SessionOnly::check(store.secrets().as_ref(), || {
            store
                .mcp_server_has_session_only_secret(&cfg_for_store.id)
                .unwrap_or_default()
        })
        .map(SessionOnly::notice);
        Ok::<_, shale_store::StoreError>((store.get_mcp_server(&cfg_for_store.id), session_only))
    })
    .await;
    state.refresh_session_only_keys();
    match result {
        Ok(Ok((Ok(rehydrated), session_only))) => {
            let should_connect = rehydrated.enabled;
            notify_argument_credentials(state, &rehydrated);
            state.begin_always_allow_revocation(&server_id);
            state.mcp.upsert_server(rehydrated).await;
            state.invalidate_mcp_snapshot_secrets();
            prune_saved_always_allow_for_server(state, &server_id).await;
            emit_paused_mcp_servers(state).await;
            state.emit_mcp_snapshot();
            if let Some(notice) = session_only {
                state.notify(
                    NotificationLevel::Warning,
                    "MCP Server Saved (Session Only)",
                    format!("Saved MCP server \"{name}\". {notice}"),
                );
            } else {
                state.notify(
                    NotificationLevel::Success,
                    "MCP Server Saved",
                    format!("Saved MCP server \"{name}\"."),
                );
            }

            if should_connect {
                let s = Arc::clone(state);
                tokio::spawn(async move {
                    if let Err(err) = s.mcp.connect(&server_id).await {
                        s.notify(
                            NotificationLevel::Warning,
                            "MCP Connection Failed",
                            format!("Server `{server_id}` failed to connect: {err}"),
                        );
                    }
                    s.emit_mcp_snapshot();
                });
            }
        }
        Ok(Ok((Err(err), _))) => {
            state.invalidate_mcp_snapshot_secrets();
            state.notify(
                NotificationLevel::Error,
                "MCP Reload Failed",
                format!("Saved MCP server \"{name}\", but could not load it again: {err}"),
            );
        }
        Ok(Err(err)) => {
            // The form already lists the server as saved and has dropped the typed
            // values. Show what is really stored, so that editing the server does
            // not offer to keep a secret that was never saved.
            state.emit_mcp_snapshot();
            state.notify(
                NotificationLevel::Error,
                "MCP Save Failed",
                format!(
                    "The changes to MCP server \"{name}\" were not saved: {err}. Enter them again, including any secret values."
                ),
            );
        }
        Err(err) => tracing::error!(error = %err, "save mcp server panicked"),
    }
}

pub(super) async fn handle_set_mcp_server_enabled(
    state: &Arc<EngineState>,
    server_id: String,
    enabled: bool,
) {
    // A server from a library file can lack arguments, a part of its address or values.
    if enabled && let Some((name, reason)) = state.mcp.missing_parts_reason(&server_id) {
        // The window shows the server as turned on already.
        state.emit_mcp_snapshot();
        state.notify(
            NotificationLevel::Warning,
            "MCP Server Not Complete",
            format!("\"{name}\" was not turned on. {reason}"),
        );
        return;
    }
    let store = Arc::clone(&state.store);
    let sid = server_id.clone();
    match tokio::task::spawn_blocking(move || store.set_mcp_server_enabled(&sid, enabled)).await {
        Ok(Ok(rehydrated)) => {
            if state.mcp.set_enabled(&server_id, enabled).await.is_err() {
                state.mcp.upsert_server(rehydrated).await;
            }
            emit_paused_mcp_servers(state).await;
            state.emit_mcp_snapshot();

            if enabled {
                spawn_mcp_connect(state, server_id);
            }
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "MCP Toggle Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "set_mcp_server_enabled panicked"),
    }
}

/// Connects a server that was just enabled, without holding up the MCP lane.
fn spawn_mcp_connect(state: &Arc<EngineState>, server_id: String) {
    let s = Arc::clone(state);
    tokio::spawn(async move {
        if let Err(err) = s.mcp.connect(&server_id).await {
            s.notify(
                NotificationLevel::Warning,
                "MCP Connection Failed",
                format!("Server `{server_id}` failed to connect: {err}"),
            );
        } else {
            reconcile_saved_always_allow(&s).await;
        }
        s.emit_mcp_snapshot();
    });
}

/// Pauses all enabled servers or brings the paused ones back.
///
/// The store decides which servers are affected, because the list in the window that
/// sent the command can be out of date.
pub(super) async fn handle_set_mcp_servers_paused(state: &Arc<EngineState>, paused: bool) {
    let store = Arc::clone(&state.store);
    let changed = tokio::task::spawn_blocking(move || {
        if paused {
            store.pause_mcp_servers()
        } else {
            store.resume_mcp_servers()
        }
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|result| result.map_err(|err| err.to_string()));

    let changed = match changed {
        Ok(changed) => changed,
        Err(err) => {
            state.notify(NotificationLevel::Error, "MCP Toggle Failed", err);
            Vec::new()
        }
    };
    // All at once: closing a server can take seconds, and until its turn came the next one
    // would still accept calls.
    let switched = futures::future::join_all(
        changed
            .iter()
            .map(|server_id| state.mcp.set_enabled(server_id, !paused)),
    )
    .await;
    for (server_id, result) in changed.iter().zip(switched) {
        if result.is_ok() {
            continue;
        }
        // Not loaded yet, for example because loading it failed at startup.
        let store = Arc::clone(&state.store);
        let id = server_id.clone();
        match tokio::task::spawn_blocking(move || store.get_mcp_server(&id)).await {
            Ok(Ok(config)) => state.mcp.upsert_server(config).await,
            Ok(Err(err)) => tracing::warn!(error = %err, "could not load an MCP server"),
            Err(err) => tracing::error!(error = %err, "loading an MCP server panicked"),
        }
    }
    // Sent even if nothing changed: the window has already shown the expected result.
    emit_paused_mcp_servers(state).await;
    state.emit_mcp_snapshot();

    if !paused {
        for server_id in changed {
            spawn_mcp_connect(state, server_id);
        }
    }
}

/// Tells the windows which servers the MCP button would bring back.
///
/// Must run on the MCP lane, so that an older list cannot arrive after a newer one.
pub(super) async fn emit_paused_mcp_servers(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.paused_mcp_servers()).await {
        Ok(Ok(server_ids)) => state.emit(CoreEvent::McpPausedServersUpdated { server_ids }),
        Ok(Err(err)) => tracing::warn!(error = %err, "could not read the paused MCP servers"),
        Err(err) => tracing::error!(error = %err, "reading the paused MCP servers panicked"),
    }
}

/// Starts a browser sign-in. It can wait minutes for the user, so it runs
/// outside the MCP lane, which must stay free for other server commands.
pub(super) fn dispatch_sign_in_mcp_server(state: &Arc<EngineState>, server_id: String) {
    let s = Arc::clone(state);
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = s.shutdown.cancelled() => {}
            () = sign_in_and_connect(&s, &server_id) => {}
        }
    });
}

async fn sign_in_and_connect(state: &Arc<EngineState>, server_id: &str) {
    let launcher = Arc::clone(&state.config.browser_opener.0);
    let signed_in = state.mcp.sign_in(server_id, launcher).await;
    state.invalidate_mcp_snapshot_secrets();
    state.emit_mcp_snapshot();
    match signed_in {
        Ok(true) => {}
        Ok(false) => return,
        Err(err) => {
            state.notify(
                NotificationLevel::Warning,
                "MCP Sign-In Failed",
                format!("Server `{server_id}`: {err}"),
            );
            return;
        }
    }
    match state.mcp.connect(server_id).await {
        Ok(()) => reconcile_saved_always_allow(state).await,
        Err(err) => state.notify(
            NotificationLevel::Warning,
            "MCP Connection Failed",
            format!("Signed in to `{server_id}`, but it failed to connect: {err}"),
        ),
    }
    state.emit_mcp_snapshot();
}

pub(super) async fn handle_sign_out_mcp_server(state: &Arc<EngineState>, server_id: String) {
    if let Err(err) = state.mcp.sign_out(&server_id).await {
        state.notify(
            NotificationLevel::Error,
            "MCP Sign-Out Failed",
            format!("Server `{server_id}`: {err}"),
        );
    }
    state.invalidate_mcp_snapshot_secrets();
    state.emit_mcp_snapshot();
}

pub(super) async fn handle_set_mcp_oauth_client_id(
    state: &Arc<EngineState>,
    server_id: String,
    client_id: Option<String>,
) {
    if let Err(err) = state.mcp.set_oauth_client_id(&server_id, client_id).await {
        state.notify(
            NotificationLevel::Error,
            "MCP Save Failed",
            format!("Could not save the OAuth client ID for `{server_id}`: {err}"),
        );
    }
    state.invalidate_mcp_snapshot_secrets();
    state.emit_mcp_snapshot();
}

impl EngineState {
    pub(super) fn emit_mcp_snapshot(&self) {
        self.emit(CoreEvent::McpAuthUpdated {
            servers: self.mcp.auth_states(),
        });
        let mut tools = self.mcp.tools();
        self.emit(CoreEvent::TokensMeasured(TokenMeasurement::ToolSchemas {
            tokens: estimate_tool_schema_tokens(&tools),
        }));
        // The built-in web tools have no server, but windows need their definition
        // too: "Always allow" is refused without the one that was shown.
        tools.extend(builtin_web_tool_specs());
        self.emit(CoreEvent::McpServersUpdated {
            servers: self.mcp.servers(),
            tools,
        });
        self.emit(CoreEvent::McpCatalogUpdated {
            catalog: self.mcp.catalog(),
        });
    }

    pub(super) fn emit_elicitations(&self) {
        self.emit(CoreEvent::McpElicitationsUpdated {
            requests: self.mcp.elicitations().pending(),
        });
    }

    fn pending_always_allow_revocations(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.pending_always_allow_revocations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Blocks grants for `scope`, a scoped tool key or a server id, until
    /// [`Self::finish_always_allow_revocation`] is called for it.
    pub(super) fn begin_always_allow_revocation(&self, scope: &str) {
        *self
            .pending_always_allow_revocations()
            .entry(scope.to_owned())
            .or_default() += 1;
    }

    fn finish_always_allow_revocation(&self, scope: &str) {
        let mut pending = self.pending_always_allow_revocations();
        if let Some(count) = pending.get_mut(scope) {
            *count -= 1;
            if *count == 0 {
                pending.remove(scope);
            }
        }
    }

    pub(super) fn saved_always_allow(&self) -> SavedAlwaysAllow {
        self.saved_always_allow
            .lock()
            .map(|saved| saved.clone())
            .unwrap_or_default()
    }

    /// Every key with a saved or an active grant. Can name a key twice.
    fn held_always_allow_keys(&self) -> Vec<String> {
        let mut held = self.saved_always_allow().keys;
        held.extend(self.mcp.always_allowed_canonical_keys());
        held
    }

    /// Sends preferences to every window, then the grants that are in force.
    ///
    /// The list in `preferences` can still name a tool whose revocation waits for
    /// its turn on the preferences lane. Every event with that list goes through
    /// here, so that no window shows such a tool as allowed again.
    ///
    /// The voice settings are the ones the user chose, also while they could not be
    /// saved.
    pub(super) fn emit_preferences(&self, mut preferences: AppPreferences) {
        preferences.voice = self.chosen_voice_settings();
        // Held while sending. An event with an older list could otherwise overtake
        // the one that a revocation sends.
        let pending = self.pending_always_allow_revocations();
        preferences
            .always_allow_tools
            .retain(|key| !is_always_allow_revocation_pending(&pending, key));
        self.emit(CoreEvent::PreferencesLoaded { preferences });
        self.emit(self.always_allow_event(&pending));
    }

    /// Tells every window which grants are in force and which revocations are not
    /// saved, without touching their other settings.
    pub(super) fn emit_always_allow(&self) {
        // Held while sending, see `emit_preferences`.
        let pending = self.pending_always_allow_revocations();
        self.emit(self.always_allow_event(&pending));
    }

    fn always_allow_event(&self, pending: &HashMap<String, usize>) -> CoreEvent {
        let saved = self.saved_always_allow();
        let unsaved_revocations = saved.unsaved_revocations();
        let mut granted = saved.keys;
        granted.retain(|key| !is_always_allow_revocation_pending(pending, key));
        CoreEvent::AlwaysAllowChanged {
            granted,
            unsaved_revocations,
        }
    }

    /// Makes the tool behind a canonical key ask again, whether or not the change
    /// can be saved.
    fn withdraw_always_allow(&self, key: &str) {
        if let Some((server_id, tool_name)) = parse_scoped_tool_key(key) {
            self.mcp.revoke_always_allow(server_id, tool_name);
        }
        if let Ok(mut saved) = self.saved_always_allow.lock() {
            saved.withdraw(key);
        }
    }

    /// Withdraws the grants that `preferences` no longer list, for preferences
    /// that could not be saved.
    pub(super) fn withdraw_unlisted_always_allow(&self, preferences: &AppPreferences) {
        for key in self.held_always_allow_keys() {
            if !preferences.always_allow_tools.contains(&key) {
                self.withdraw_always_allow(&key);
            }
        }
    }

    /// Cached preferences with the current saved grants, which change more often
    /// than the cache does.
    pub(super) fn preferences_with_saved_always_allow(&self) -> AppPreferences {
        let mut preferences = self.current_preferences();
        self.use_saved_always_allow(&mut preferences);
        preferences
    }

    /// Puts the grants that count now into preferences read from the stored row.
    pub(super) fn use_saved_always_allow(&self, preferences: &mut AppPreferences) {
        let saved = self.saved_always_allow();
        preferences.always_allow_tools = saved.keys;
        preferences.always_allow_schema_fingerprints = saved.fingerprints;
    }

    /// Returns whether a tool with a saved grant changed since it was approved.
    pub(super) fn has_drifted_saved_always_allow(&self) -> bool {
        self.saved_always_allow.lock().is_ok_and(|saved| {
            saved
                .keys
                .iter()
                .any(|key| self.mcp.gate().is_drift_revoked_canonical(key))
        })
    }

    /// Tells the user that saved grants were withdrawn without them asking for it.
    fn notify_stale_always_allow(&self, stale: &HashSet<String>) {
        if stale.is_empty() {
            return;
        }
        let mut tools: Vec<String> = stale.iter().map(|key| format!("`{key}`")).collect();
        tools.sort();
        self.notify(
            NotificationLevel::Warning,
            "\"Always Allow\" Turned Off",
            format!(
                "Shale will ask again before it runs {}. The tool or its server is no longer the \
                 one you allowed, or the permission was saved by an older version of Shale. You \
                 can choose \"Always allow\" again the next time you are asked.",
                tools.join(", ")
            ),
        );
    }

    /// Re-applies the grants in `saved` whose live tool and server are still the
    /// approved ones and returns the keys that are stale: the tool or its server
    /// changed, the tool is gone, or the key was saved without a fingerprint.
    /// Tools on servers that are not connected cannot be checked yet, so they are
    /// neither granted nor returned. The same goes for grants that the user has
    /// just revoked, which their own change removes.
    pub(super) fn restore_verified_always_allow(
        &self,
        saved: &SavedAlwaysAllow,
    ) -> HashSet<String> {
        saved
            .keys
            .iter()
            .filter(|key| {
                let Some((server_id, tool_name)) = parse_scoped_tool_key(key) else {
                    return true;
                };
                // Held so that a revocation cannot arrive between check and grant.
                let pending = self.pending_always_allow_revocations();
                if is_always_allow_revocation_pending(&pending, key) {
                    return false;
                }
                let approved = saved.fingerprints.get(*key);
                let restored = self
                    .mcp
                    .restore_always_allow(server_id, tool_name, |binding| {
                        approved
                            .is_some_and(|expected| *expected == saved_grant_fingerprint(binding))
                    });
                matches!(restored, Ok(false))
            })
            .cloned()
            .collect()
    }

    /// Makes the `Always allow` fields of preferences about to be saved
    /// consistent with what the user approved.
    ///
    /// The list in a save is a snapshot held by the UI and may be out of date, so
    /// it can only withdraw grants. Fingerprints always come from the engine.
    pub(super) fn bind_always_allow_preferences(&self, preferences: &mut AppPreferences) {
        let saved = self.saved_always_allow();
        preferences.always_allow_schema_fingerprints = saved.fingerprints;
        let stale =
            self.restore_verified_always_allow(&SavedAlwaysAllow::from_preferences(preferences));
        preferences
            .always_allow_tools
            .retain(|key| !stale.contains(key));
        preferences.sanitize();
        // An out-of-date list can name tools that were withdrawn before. The user
        // has already heard of those.
        let newly_stale = stale
            .into_iter()
            .filter(|key| saved.keys.contains(key))
            .collect();
        self.notify_stale_always_allow(&newly_stale);
    }

    /// Adopts just-persisted preferences as the saved grants, revoking active
    /// grants that they no longer list.
    pub(super) fn adopt_always_allow_preferences(&self, preferences: &AppPreferences) {
        if let Ok(mut saved) = self.saved_always_allow.lock() {
            *saved = SavedAlwaysAllow::from_preferences(preferences);
        }
        for active_key in self.mcp.always_allowed_canonical_keys() {
            if !preferences.always_allow_tools.contains(&active_key)
                && let Some((server_id, tool_name)) = parse_scoped_tool_key(&active_key)
            {
                self.mcp.revoke_always_allow(server_id, tool_name);
            }
        }
    }
}
