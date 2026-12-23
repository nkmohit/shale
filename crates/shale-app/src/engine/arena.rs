use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use futures::StreamExt as _;
use shale_core::{
    ArenaColumn, ArenaContext, ArenaSession, ArenaSessionId, ArenaTarget, ConversationId,
    CoreEvent, MAX_ARENA_COLUMNS, Message, MessageId, MessageStatus, NotificationLevel,
    ResponseLatency, TokenUsage,
};
use shale_mcp::{ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, ProviderError, coalesce_stream,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::knowledge::inject_knowledge_context;
use super::scheduler::LaneKey;
use super::*;

pub(super) struct ArenaRun {
    session: ArenaSession,
    pub(super) cancel: CancellationToken,
    /// Child tokens of `cancel`, indexed like the session's columns.
    column_cancels: Vec<CancellationToken>,
    remaining_columns: usize,
    persist_lock: Arc<AsyncMutex<()>>,
}

/// RAII cleanup guard ensuring every spawned Arena column task always decrements
/// `remaining_columns` and removes the finished session from `active_arenas`.
pub(super) struct ArenaColumnGuard {
    state: Arc<EngineState>,
    session_id: ArenaSessionId,
    finished: bool,
}

impl Drop for ArenaColumnGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.state.decrement_arena_column(self.session_id);
        }
    }
}

pub(super) fn dispatch_stop_arena(state: &Arc<EngineState>, session_id: ArenaSessionId) {
    state.cancel_arena_session(session_id);
}

pub(super) fn dispatch_stop_arena_column(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
) {
    if let Ok(arenas) = state.active_arenas.lock()
        && let Some(token) = arenas
            .get(&session_id)
            .and_then(|run| run.column_cancels.get(column_index))
    {
        token.cancel();
    }
}

/// Loads the messages every column of `session` is asked to answer, ending with its prompt.
async fn load_arena_history(
    state: &Arc<EngineState>,
    session: &ArenaSession,
) -> Result<Vec<Message>, String> {
    let Some(context) = session.context else {
        // A standalone prompt belongs to no stored conversation.
        return Ok(vec![Message::user(
            ConversationId::new(),
            None,
            session.prompt.clone(),
        )]);
    };
    let ArenaContext {
        conversation_id,
        leaf_id,
        ..
    } = context;
    if state.is_conversation_deleted(conversation_id) {
        return Err("The conversation was deleted.".into());
    }
    let mut history = match state.cached_tree_clone(conversation_id) {
        Some(tree) => tree.active_path(leaf_id).into_iter().cloned().collect(),
        None => {
            let store = Arc::clone(&state.store);
            tokio::task::spawn_blocking(move || {
                let tree = store.load_tree(conversation_id)?;
                let path: Vec<Message> = tree.active_path(leaf_id).into_iter().cloned().collect();
                Ok::<_, shale_store::StoreError>(path)
            })
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?
        }
    };
    if history.is_empty() {
        return Err("The selected message is no longer in the conversation.".into());
    }
    if history.iter().any(|m| m.status.is_in_progress()) {
        return Err("Wait for the current reply to finish, or stop it first.".into());
    }
    let mut prompt = Message::user(conversation_id, Some(leaf_id), session.prompt.clone());
    prompt.id = context.user_message_id;
    history.push(prompt);
    Ok(history)
}

pub(super) async fn handle_run_arena(
    state: &Arc<EngineState>,
    prompt: String,
    targets: Vec<ArenaTarget>,
    context: Option<ArenaContext>,
) {
    if targets.is_empty() || targets.len() > MAX_ARENA_COLUMNS {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Arena Request",
            format!("Arena requires between 1 and {MAX_ARENA_COLUMNS} model targets."),
        );
        return;
    }

    let columns: Vec<ArenaColumn> = targets
        .iter()
        .map(|t| ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone()))
        .collect();

    let session = match ArenaSession::new(prompt, columns) {
        Ok(s) => match context {
            Some(context) => s.with_context(context),
            None => s,
        },
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Error", err.to_string());
            return;
        }
    };

    let history = match load_arena_history(state, &session).await {
        Ok(history) => Arc::new(history),
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Error", err);
            return;
        }
    };

    let session_id = session.id;
    let cancel = state.shutdown.child_token();
    let column_cancels: Vec<CancellationToken> =
        targets.iter().map(|_| cancel.child_token()).collect();
    let requests: Vec<ArenaColumnRequest> = targets
        .into_iter()
        .enumerate()
        .map(|(idx, target)| ArenaColumnRequest::new(&session, idx, &history, target))
        .collect();

    {
        let store = Arc::clone(&state.store);
        let sess_snap = session.clone();
        match tokio::task::spawn_blocking(move || store.save_arena_session(&sess_snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist initial Arena session", err);
            }
            Err(err) => {
                state.report_persistence_error("Arena session persistence task failed", err);
            }
        }
    }

    // Atomically cancel any previously streaming Arena run, register the new session,
    // and emit ArenaStarted before superseded columns can finish and emit ArenaColumnFinished.
    if let Ok(mut guard) = state.active_arenas.lock() {
        for run in guard.values() {
            run.cancel.cancel();
        }
        guard.insert(
            session_id,
            ArenaRun {
                session: session.clone(),
                cancel,
                column_cancels: column_cancels.clone(),
                remaining_columns: requests.len(),
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        state.sync_active_arena_count(guard.len());
        state.emit(CoreEvent::ArenaStarted {
            session: Box::new(session),
        });
    }

    // Spawn up to 4 concurrent streaming column tasks, each with its own 8 ms coalescer.
    for (request, col_cancel) in requests.into_iter().zip(column_cancels) {
        tokio::spawn(run_arena_column(Arc::clone(state), request, col_cancel));
    }
}

/// Runs one column of an Arena session again. The other columns keep their answers or streams.
pub(super) async fn handle_retry_arena_column(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    target: ArenaTarget,
) {
    // Waiting for a column that is just finishing guarantees that a run missing from
    // `active_arenas` has its final snapshot in the store.
    let persist_lock = state.arena_persist_lock(session_id);
    let _persist_guard = match persist_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let live = state.active_arenas.lock().ok().and_then(|arenas| {
        arenas.get(&session_id).map(|run| {
            let running = run
                .session
                .columns
                .get(column_index)
                .is_some_and(|col| col.status.is_in_progress());
            (run.session.clone(), running)
        })
    });
    let stored = match live {
        // A second click on Retry must not start the column twice.
        Some((_, true)) => return,
        Some((session, false)) => session,
        None => {
            let store = Arc::clone(&state.store);
            match tokio::task::spawn_blocking(move || store.load_arena_session(session_id)).await {
                Ok(Ok(session)) => session,
                Ok(Err(err)) => {
                    state.notify(NotificationLevel::Error, "Arena Retry", err.to_string());
                    return;
                }
                Err(err) => {
                    tracing::error!(error = %err, "load_arena_session panicked");
                    return;
                }
            }
        }
    };
    let history = match load_arena_history(state, &stored).await {
        Ok(history) => Arc::new(history),
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Retry", err);
            return;
        }
    };

    let restarted = {
        let Ok(mut arenas) = state.active_arenas.lock() else {
            return;
        };
        // Other columns may have streamed or finished since the clone above, so a live session is
        // changed in place.
        let is_new_run = !arenas.contains_key(&session_id);
        let run = arenas.entry(session_id).or_insert_with(|| {
            let cancel = state.shutdown.child_token();
            ArenaRun {
                column_cancels: stored
                    .columns
                    .iter()
                    .map(|_| cancel.child_token())
                    .collect(),
                session: stored,
                cancel,
                remaining_columns: 0,
                persist_lock: Arc::new(AsyncMutex::new(())),
            }
        });
        let restart = run.session.restart_column(
            column_index,
            target.provider_kind,
            target.model_id.clone(),
            target.params.clone(),
        );
        match restart {
            Ok(()) => {
                if run.cancel.is_cancelled() {
                    // The whole run was stopped and other columns are still winding down.
                    run.cancel = state.shutdown.child_token();
                }
                let col_cancel = run.cancel.child_token();
                run.column_cancels[column_index] = col_cancel.clone();
                run.remaining_columns += 1;
                let session = run.session.clone();
                state.sync_active_arena_count(arenas.len());
                // Emitted under the lock so that it precedes every delta of the new attempt.
                state.emit(CoreEvent::ArenaColumnRestarted {
                    session_id,
                    column_index,
                    column: Box::new(session.columns[column_index].clone()),
                });
                Ok((session, col_cancel))
            }
            Err(err) => {
                if is_new_run {
                    arenas.remove(&session_id);
                }
                Err(err)
            }
        }
    };
    let (session, col_cancel) = match restarted {
        Ok(pair) => pair,
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Retry", err.to_string());
            return;
        }
    };

    let request = ArenaColumnRequest::new(&session, column_index, &history, target);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.save_arena_session(&session)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => state.report_persistence_error("Failed to persist Arena session", err),
        Err(err) => state.report_persistence_error("Arena session persistence task failed", err),
    }
    tokio::spawn(run_arena_column(Arc::clone(state), request, col_cancel));
}

/// Everything one column task needs to send its request.
pub(super) struct ArenaColumnRequest {
    session_id: ArenaSessionId,
    column_index: usize,
    history: Arc<Vec<Message>>,
    target: ArenaTarget,
    /// Conversation and reserved answer ID to attach knowledge citations to, when enabled.
    knowledge: Option<(ConversationId, MessageId)>,
}

impl ArenaColumnRequest {
    fn new(
        session: &ArenaSession,
        column_index: usize,
        history: &Arc<Vec<Message>>,
        target: ArenaTarget,
    ) -> Self {
        let message_id = session
            .columns
            .get(column_index)
            .and_then(|col| col.message_id);
        Self {
            session_id: session.id,
            column_index,
            history: Arc::clone(history),
            target,
            knowledge: session
                .context
                .filter(|context| context.use_knowledge)
                .and_then(|context| Some((context.conversation_id, message_id?))),
        }
    }
}

pub(super) async fn run_arena_column(
    state: Arc<EngineState>,
    request: ArenaColumnRequest,
    cancel: CancellationToken,
) {
    let ArenaColumnRequest {
        session_id,
        column_index,
        history,
        mut target,
        knowledge,
    } = request;
    let mut guard = ArenaColumnGuard {
        state: Arc::clone(&state),
        session_id,
        finished: false,
    };

    if cancel.is_cancelled() {
        finish_arena_column(
            &state,
            ArenaColumnCompletion {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                status: MessageStatus::Cancelled,
            },
            &mut guard,
        )
        .await;
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(target.provider_id, target.provider_kind)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let status = if cancel.is_cancelled() {
                MessageStatus::Cancelled
            } else {
                MessageStatus::Error(err)
            };
            finish_arena_column(
                &state,
                ArenaColumnCompletion {
                    session_id,
                    column_index,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    status,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };

    if let Some((conversation_id, message_id)) = knowledge {
        // Returns early only when cancelled, which the check below handles.
        inject_knowledge_context(
            &state,
            conversation_id,
            message_id,
            &history,
            &mut target.params,
            &cancel,
            &AtomicBool::new(false),
        )
        .await;
    }

    if cancel.is_cancelled() {
        finish_arena_column(
            &state,
            ArenaColumnCompletion {
                session_id,
                column_index,
                usage: None,
                latency: None,
                cost_usd: None,
                status: MessageStatus::Cancelled,
            },
            &mut guard,
        )
        .await;
        return;
    }

    // Earlier tool results are trimmed to this model's context window, as in chat.
    let mut messages = history.as_ref().clone();
    let tool_output_budget = state.config.tool_output_budget.unwrap_or_else(|| {
        ToolOutputBudget::for_context_window(state.cached_context_window(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
    });
    apply_tool_output_budget(&mut messages, tool_output_budget);
    let req = ChatRequest::new(target.model_id.clone(), messages, target.params)
        .with_discovered_max_output_tokens(state.cached_max_output_tokens(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ));
    let started = Instant::now();

    let part_stream = match client.stream_chat(req, cancel.clone()).await {
        Ok(s) => s,
        Err(ProviderError::Cancelled) => {
            finish_arena_column(
                &state,
                ArenaColumnCompletion {
                    session_id,
                    column_index,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    status: MessageStatus::Cancelled,
                },
                &mut guard,
            )
            .await;
            return;
        }
        Err(err) => {
            let status = if cancel.is_cancelled() {
                MessageStatus::Cancelled
            } else {
                MessageStatus::Error(err.to_string())
            };
            finish_arena_column(
                &state,
                ArenaColumnCompletion {
                    session_id,
                    column_index,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    status,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };

    let coalesce_cfg = CoalesceConfig::new(target.provider_kind, &target.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(state.cached_pricing(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
        .with_started_at(started);
    let mut stream = coalesce_stream(part_stream, coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;
    let mut final_cost = None;

    loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            next_item = stream.next() => match next_item {
                Some(item) => item,
                None => break,
            },
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                if let Ok(mut arenas) = state.active_arenas.lock()
                    && let Some(run) = arenas.get_mut(&session_id)
                {
                    let _ = run.session.append_delta(
                        column_index,
                        &delta.text,
                        delta.reasoning.as_deref(),
                    );
                }
                state.emit(CoreEvent::ArenaDelta {
                    session_id,
                    column_index,
                    text_delta: delta.text,
                    reasoning_delta: delta.reasoning,
                });
            }
            Ok(CoalescedEvent::Usage(u)) => {
                final_usage = Some(u);
            }
            Ok(CoalescedEvent::Finished(summary)) => {
                if summary.usage.is_some() {
                    final_usage = summary.usage;
                }
                final_latency = Some(summary.latency);
                final_cost = summary.cost_usd;
            }
            Ok(CoalescedEvent::ToolCall { .. }) => {}
            Err(ProviderError::Cancelled) => {
                finish_arena_column(
                    &state,
                    ArenaColumnCompletion {
                        session_id,
                        column_index,
                        usage: final_usage,
                        latency: final_latency,
                        cost_usd: final_cost,
                        status: MessageStatus::Cancelled,
                    },
                    &mut guard,
                )
                .await;
                return;
            }
            Err(err) => {
                let status = if cancel.is_cancelled() {
                    MessageStatus::Cancelled
                } else {
                    MessageStatus::Error(err.to_string())
                };
                finish_arena_column(
                    &state,
                    ArenaColumnCompletion {
                        session_id,
                        column_index,
                        usage: final_usage,
                        latency: final_latency,
                        cost_usd: final_cost,
                        status,
                    },
                    &mut guard,
                )
                .await;
                return;
            }
        }
    }

    let status = if cancel.is_cancelled() {
        MessageStatus::Cancelled
    } else {
        MessageStatus::Complete
    };

    let latency = final_latency.unwrap_or_else(|| {
        let total_ms = started.elapsed().as_millis() as u64;
        ResponseLatency::from_metrics(
            total_ms,
            total_ms,
            final_usage.map_or(0, |u| u.output_tokens),
        )
    });

    finish_arena_column(
        &state,
        ArenaColumnCompletion {
            session_id,
            column_index,
            usage: final_usage,
            latency: Some(latency),
            cost_usd: final_cost,
            status,
        },
        &mut guard,
    )
    .await;
}

struct ArenaColumnCompletion {
    session_id: ArenaSessionId,
    column_index: usize,
    usage: Option<TokenUsage>,
    latency: Option<ResponseLatency>,
    cost_usd: Option<f64>,
    status: MessageStatus,
}

async fn finish_arena_column(
    state: &Arc<EngineState>,
    completion: ArenaColumnCompletion,
    guard: &mut ArenaColumnGuard,
) {
    let ArenaColumnCompletion {
        session_id,
        column_index,
        usage,
        latency,
        cost_usd,
        status,
    } = completion;
    let persist_lock = state.arena_persist_lock(session_id);
    let _persist_guard = match persist_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    let (snapshot, is_last_column) = {
        state
            .active_arenas
            .lock()
            .ok()
            .map_or((None, false), |mut arenas| {
                let mut is_last = false;
                let snap = if let Some(run) = arenas.get_mut(&session_id) {
                    if let Some(col) = run.session.columns.get_mut(column_index) {
                        col.usage = usage;
                        col.latency = latency;
                        col.cost_usd = cost_usd;
                        col.status = status.clone();
                    }
                    run.remaining_columns = run.remaining_columns.saturating_sub(1);
                    is_last = run.is_finished();
                    Some(run.session.clone())
                } else {
                    None
                };
                (snap, is_last)
            })
    };
    guard.finished = true;

    let mut saved_ok = false;
    let mut col_cost_meta = None;
    let mut session_has_usage = false;
    // Once a winner is picked, a slower column joins the branches when it completes.
    let late_branch = snapshot.clone().filter(|sess| {
        sess.context.is_some()
            && sess.winner.is_some()
            && sess
                .columns
                .get(column_index)
                .is_some_and(ArenaColumn::has_answer)
    });
    if let Some(sess) = snapshot {
        session_has_usage = sess.columns.iter().any(|c| c.usage.is_some());
        col_cost_meta = sess
            .columns
            .get(column_index)
            .map(|c| (c.provider_kind, c.model_id.clone()));
        let store = Arc::clone(&state.store);
        match tokio::task::spawn_blocking(move || store.save_arena_session(&sess)).await {
            Ok(Ok(())) => {
                saved_ok = true;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist Arena session", err);
            }
            Err(err) => {
                state.report_persistence_error("Arena session persistence task failed", err);
            }
        }
    }
    // The run is dropped only after its final snapshot is stored, still under the persist lock, so
    // a winner pick or retry finds either the live session or the finished one.
    if let Ok(mut arenas) = state.active_arenas.lock() {
        if arenas.get(&session_id).is_some_and(ArenaRun::is_finished) {
            arenas.remove(&session_id);
        }
        state.sync_active_arena_count(arenas.len());
    }
    drop(_persist_guard);
    if let Some(session) = late_branch {
        enqueue_arena_branches(state, session, None);
    }

    state.emit(CoreEvent::ArenaColumnFinished {
        session_id,
        column_index,
        usage,
        latency,
        cost_usd,
        status,
    });

    if saved_ok {
        if let (Some(col_usage), Some((provider_kind, model_id))) = (usage, col_cost_meta) {
            state
                .record_incremental_cost(provider_kind, &model_id, col_usage, cost_usd)
                .await;
        } else if is_last_column && session_has_usage {
            state.emit_cost_summary().await;
        }
    }
}

pub(super) async fn handle_pick_arena_winner(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
) {
    // Held across the write so that a column finishing meanwhile cannot be overwritten by an
    // older snapshot of the session.
    let persist_lock = state.arena_persist_lock(session_id);
    let _persist_guard = match persist_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let updated = {
        state.active_arenas.lock().ok().and_then(|mut arenas| {
            let run = arenas.get_mut(&session_id)?;
            run.session.pick_winner(column_index).ok()?;
            Some(run.session.clone())
        })
    };

    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let mut session = match updated {
            Some(s) => s,
            None => {
                let mut loaded = store.load_arena_session(session_id)?;
                loaded.pick_winner(column_index)?;
                loaded
            }
        };
        if session.winner != Some(column_index) {
            session.pick_winner(column_index)?;
        }
        store.save_arena_session(&session)?;
        Ok::<_, shale_store::StoreError>(session)
    })
    .await;

    match res {
        Ok(Ok(session)) => {
            state.emit(CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            });
            let winner_id = session
                .columns
                .get(column_index)
                .filter(|col| col.has_answer())
                .and_then(|col| col.message_id);
            if session.context.is_some() && winner_id.is_some() {
                enqueue_arena_branches(state, session, winner_id);
            }
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Warning,
                "Arena Winner",
                format!("Could not record winner: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "pick_arena_winner panicked"),
    }
}

/// Queues [`add_arena_branches`] behind other work on the conversation, which owns its tree.
fn enqueue_arena_branches(
    state: &Arc<EngineState>,
    session: ArenaSession,
    activate: Option<MessageId>,
) {
    let Some(context) = session.context else {
        return;
    };
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::Conversation(context.conversation_id), async move {
        add_arena_branches(&s, context.conversation_id, &session, activate).await;
    });
}

/// Adds the prompt and completed columns of `session` that are not yet in the conversation as
/// sibling branches, and makes the branch through `activate` the active one if it is not already.
async fn add_arena_branches(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    session: &ArenaSession,
    activate: Option<MessageId>,
) {
    let report = |err: String| {
        state.notify(
            NotificationLevel::Error,
            "Arena Branches",
            format!("Could not add the Arena answers to the conversation: {err}"),
        );
    };
    if state.is_conversation_deleted(conversation_id) {
        if activate.is_some() {
            report("the conversation was deleted".into());
        }
        return;
    }

    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let loaded = tokio::task::spawn_blocking(move || match cached {
        Some(tree) => Ok(tree),
        None => store.load_tree(conversation_id),
    })
    .await;
    let mut tree = match loaded {
        Ok(Ok(tree)) => tree,
        Ok(Err(err)) => return report(err.to_string()),
        Err(err) => return report(err.to_string()),
    };
    let messages = session.branch_messages(|id| tree.get(id).is_some());
    let active_path: HashSet<MessageId> = tree.current_active_path().iter().map(|m| m.id).collect();
    let activate = activate.filter(|id| !active_path.contains(id));
    if messages.is_empty() && activate.is_none() {
        return;
    }
    if activate.is_some() {
        state
            .cancel_and_drain_conversation_stream(conversation_id, None, false, "branch switched")
            .await;
    }

    if let Err(err) = tree.insert_branches(messages.clone(), activate) {
        return report(err.to_string());
    }
    // Picking a winner again returns to the end of the branch that grew below it.
    let active_leaf = activate.and(tree.conversation().active_leaf);
    let store = Arc::clone(&state.store);
    let to_store = messages.clone();
    match tokio::task::spawn_blocking(move || {
        store.insert_arena_branches(conversation_id, &to_store, active_leaf)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return report(err.to_string()),
        Err(err) => return report(err.to_string()),
    }
    // Applied in place because a chat stream may be updating the cached tree at the same time.
    state.insert_cached_branches(conversation_id, &messages, active_leaf);

    // No cost is recorded here: `finish_arena_column` already counted every column.
    state.emit(CoreEvent::BranchesAdded {
        conversation_id,
        messages,
        active_leaf,
    });
    state
        .emit_conversation_summary_updated(conversation_id)
        .await;
}

impl ArenaRun {
    /// Returns `true` when no column task will write to this run any more.
    fn is_finished(&self) -> bool {
        self.remaining_columns == 0
            || self
                .session
                .columns
                .iter()
                .all(|c| !c.status.is_in_progress())
    }
}

impl EngineState {
    fn arena_persist_lock(&self, session_id: ArenaSessionId) -> Option<Arc<AsyncMutex<()>>> {
        self.active_arenas.lock().ok().and_then(|arenas| {
            arenas
                .get(&session_id)
                .map(|run| Arc::clone(&run.persist_lock))
        })
    }

    pub(super) fn sync_active_arena_count(&self, count: usize) {
        self.active_arena_count.store(count, Ordering::SeqCst);
    }

    pub(super) fn cancel_arena_session(&self, session_id: ArenaSessionId) -> bool {
        let Ok(guard) = self.active_arenas.lock() else {
            return false;
        };
        if let Some(run) = guard.get(&session_id)
            && !run.cancel.is_cancelled()
        {
            run.cancel.cancel();
            return true;
        }
        false
    }

    pub(super) fn decrement_arena_column(&self, session_id: ArenaSessionId) {
        if let Ok(mut arenas) = self.active_arenas.lock() {
            let remove = if let Some(run) = arenas.get_mut(&session_id) {
                run.remaining_columns = run.remaining_columns.saturating_sub(1);
                run.remaining_columns == 0
            } else {
                false
            };
            if remove {
                arenas.remove(&session_id);
            }
            self.sync_active_arena_count(arenas.len());
        }
    }
}
