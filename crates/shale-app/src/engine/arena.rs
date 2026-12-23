use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use futures::StreamExt as _;
use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionId, ArenaTarget, ConversationId, CoreEvent,
    MAX_ARENA_COLUMNS, Message, MessageStatus, NotificationLevel, ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, PromptReuse, ProviderError, coalesce_stream,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::*;

pub(super) struct ArenaRun {
    session: ArenaSession,
    pub(super) cancel: CancellationToken,
    remaining_columns: usize,
    persist_lock: Arc<AsyncMutex<()>>,
}

/// RAII cleanup guard ensuring every spawned Arena column task always decrements
/// `remaining_columns` and removes the finished session from `active_arenas`.
pub(super) struct ArenaColumnGuard {
    state: Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    finished: bool,
}

impl ArenaColumnGuard {
    pub(super) fn new(
        state: Arc<EngineState>,
        session_id: ArenaSessionId,
        column_index: usize,
    ) -> Self {
        Self {
            state,
            session_id,
            column_index,
            finished: false,
        }
    }
}

/// Registers `session` as a running Arena without starting its columns.
#[cfg(test)]
pub(super) fn register_test_run(state: &EngineState, session: ArenaSession) {
    let run = ArenaRun {
        remaining_columns: session.columns.len(),
        cancel: CancellationToken::new(),
        persist_lock: Arc::new(AsyncMutex::new(())),
        session,
    };
    if let Ok(mut arenas) = state.active_arenas.lock() {
        arenas.insert(run.session.id, run);
    }
}

impl Drop for ArenaColumnGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if std::thread::panicking()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            // The panicking column can no longer report its own result, so finish
            // it from a fresh task. That task's guard takes over the bookkeeping.
            let mut guard = Self::new(Arc::clone(&self.state), self.session_id, self.column_index);
            runtime.spawn(async move {
                let state = Arc::clone(&guard.state);
                let completion = ArenaColumnCompletion {
                    session_id: guard.session_id,
                    column_index: guard.column_index,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    status: MessageStatus::Error(STREAM_PANIC_ERROR.to_owned()),
                };
                finish_arena_column(&state, completion, &mut guard).await;
            });
            return;
        }
        self.state.decrement_arena_column(self.session_id);
    }
}

pub(super) fn dispatch_stop_arena(state: &Arc<EngineState>, session_id: ArenaSessionId) {
    state.cancel_arena_session(session_id);
}

pub(super) async fn handle_run_arena(
    state: &Arc<EngineState>,
    prompt: String,
    targets: Vec<ArenaTarget>,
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

    let session = match ArenaSession::new(prompt.clone(), columns) {
        Ok(s) => s,
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Error", err.to_string());
            return;
        }
    };

    let session_id = session.id;
    let cancel = state.shutdown.child_token();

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
                cancel: cancel.clone(),
                remaining_columns: targets.len(),
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        state.sync_active_arena_count(guard.len());
        state.emit(CoreEvent::ArenaStarted {
            session: Box::new(session),
        });
    }

    // Spawn up to 4 concurrent streaming column tasks, each with its own 8 ms coalescer.
    for (col_idx, target) in targets.into_iter().enumerate() {
        let s = Arc::clone(state);
        let col_cancel = cancel.child_token();
        let prompt_clone = prompt.clone();

        tokio::spawn(async move {
            run_arena_column(s, session_id, col_idx, prompt_clone, target, col_cancel).await;
        });
    }
}

pub(super) async fn run_arena_column(
    state: Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    prompt: String,
    target: ArenaTarget,
    cancel: CancellationToken,
) {
    let mut guard = ArenaColumnGuard::new(Arc::clone(&state), session_id, column_index);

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

    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let req = ChatRequest::new(target.model_id.clone(), vec![user_msg], target.params)
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_response_header_timeout(state.response_header_timeout())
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
    let persist_lock = state.active_arenas.lock().ok().and_then(|arenas| {
        arenas
            .get(&session_id)
            .map(|run| Arc::clone(&run.persist_lock))
    });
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
                let mut should_remove = false;
                let snap = if let Some(run) = arenas.get_mut(&session_id) {
                    if let Some(col) = run.session.columns.get_mut(column_index) {
                        col.usage = usage;
                        col.latency = latency;
                        col.cost_usd = cost_usd;
                        col.status = status.clone();
                    }
                    run.remaining_columns = run.remaining_columns.saturating_sub(1);
                    let all_terminal = run.session.columns.iter().all(|c| {
                        !matches!(c.status, MessageStatus::Pending | MessageStatus::Streaming)
                    });
                    should_remove = run.remaining_columns == 0 || all_terminal;
                    Some(run.session.clone())
                } else {
                    None
                };
                if should_remove {
                    arenas.remove(&session_id);
                }
                state.sync_active_arena_count(arenas.len());
                (snap, should_remove)
            })
    };
    guard.finished = true;

    let mut saved_ok = false;
    let mut col_cost_meta = None;
    let mut session_has_usage = false;
    if let Some(sess) = snapshot {
        session_has_usage = sess.columns.iter().any(|c| c.usage.is_some());
        col_cost_meta = sess
            .columns
            .get(column_index)
            .map(|c| (c.provider_kind, c.model_id.clone(), sess.created_at));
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
    drop(_persist_guard);

    state.emit(CoreEvent::ArenaColumnFinished {
        session_id,
        column_index,
        usage,
        latency,
        cost_usd,
        status,
    });

    if saved_ok {
        if let (Some(col_usage), Some((provider_kind, model_id, created_at))) =
            (usage, col_cost_meta)
        {
            state
                .record_incremental_cost(provider_kind, &model_id, col_usage, cost_usd, created_at)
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
        Ok::<_, shale_store::StoreError>(())
    })
    .await;

    match res {
        Ok(Ok(())) => {
            state.emit(CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
            });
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

impl EngineState {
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
