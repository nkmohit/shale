use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use futures::StreamExt as _;
use shale_core::{
    ArenaColumn, ArenaSession, ArenaSessionId, ArenaTarget, ConversationId, CoreEvent,
    MAX_ARENA_COLUMNS, Message, MessageStatus, ModelPricing, NotificationLevel, ResponseLatency,
    TokenUsage, estimate_cost_with_images,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, PromptReuse, ProviderError, coalesce_stream,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::turns::resolve_partial_usage;
use super::*;

pub(super) struct ArenaRun {
    session: ArenaSession,
    pub(super) cancel: CancellationToken,
    remaining_columns: usize,
    /// Serializes every SQLite write for this session, so that a column
    /// snapshot and a winner pick cannot overwrite each other.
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
                    pricing: None,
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
                pricing: None,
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
                    pricing: None,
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
                pricing: None,
                status: MessageStatus::Cancelled,
            },
            &mut guard,
        )
        .await;
        return;
    }

    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, prompt);
    let image_output = state.is_image_output_model(
        Some(resolved_cfg.id),
        target.provider_kind,
        &target.model_id,
    );
    let mut params = target.params;
    if image_output {
        // As in Chat, only the prompt is sent.
        params.system_prompt = None;
    }
    let req = ChatRequest::new(target.model_id.clone(), vec![user_msg], params)
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_response_header_timeout(state.response_header_timeout())
        .with_discovered_max_output_tokens(state.cached_max_output_tokens(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
        .with_image_output(image_output);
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
                    pricing: None,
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
                    pricing: None,
                    status,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };

    let pricing = state.cached_pricing(
        Some(resolved_cfg.id),
        target.provider_kind,
        &target.model_id,
    );
    let coalesce_cfg = CoalesceConfig::new(target.provider_kind, &target.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(pricing)
        .with_started_at(started);
    let mut stream = coalesce_stream(part_stream, coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;
    let mut final_cost = None;
    let mut first_token_ms = None;

    let status = loop {
        let item = tokio::select! {
            biased;
            _ = cancel.cancelled() => break MessageStatus::Cancelled,
            next_item = stream.next() => match next_item {
                Some(item) => item,
                None if cancel.is_cancelled() => break MessageStatus::Cancelled,
                None => break MessageStatus::Complete,
            },
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                first_token_ms.get_or_insert_with(|| started.elapsed().as_millis() as u64);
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
            Ok(CoalescedEvent::Image(attachment)) => {
                if let Ok(mut arenas) = state.active_arenas.lock()
                    && let Some(run) = arenas.get_mut(&session_id)
                {
                    let _ = run
                        .session
                        .push_attachment(column_index, (*attachment).clone());
                }
                state.emit(CoreEvent::ArenaAttachmentAdded {
                    session_id,
                    column_index,
                    attachment,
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
            Ok(
                CoalescedEvent::ToolCall { .. }
                | CoalescedEvent::WebCitation(_)
                | CoalescedEvent::ReplayState { .. },
            ) => {}
            // The summary's latency already accounts for it.
            Ok(CoalescedEvent::OutputStarted) => {}
            Err(ProviderError::Cancelled) => break MessageStatus::Cancelled,
            Err(_) if cancel.is_cancelled() => break MessageStatus::Cancelled,
            Err(err) => break MessageStatus::Error(err.to_string()),
        }
    };

    // A lane that failed before its first token has no latency worth showing.
    let failed_without_output =
        matches!(status, MessageStatus::Error(_)) && first_token_ms.is_none();
    let latency = final_latency.or_else(|| {
        if failed_without_output {
            return None;
        }
        let total_ms = started.elapsed().as_millis() as u64;
        Some(ResponseLatency::from_metrics(
            first_token_ms.unwrap_or(total_ms),
            total_ms,
            // A picture has no speed.
            final_usage
                .filter(|_| !image_output)
                .map_or(0, |u| u.output_tokens),
        ))
    });

    finish_arena_column(
        &state,
        ArenaColumnCompletion {
            session_id,
            column_index,
            usage: final_usage,
            latency,
            cost_usd: final_cost,
            pricing,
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
    /// Discovered pricing for the column's model, if any. `None` falls back to
    /// the built-in price table.
    pricing: Option<ModelPricing>,
    status: MessageStatus,
}

impl ArenaColumnCompletion {
    /// Fills in what a stopped or failed stream never reported.
    ///
    /// Most providers send usage only at the end of a stream, so a column that
    /// was cut short is billed but arrives here without usage or cost. Estimate
    /// both from the partial text in `column`, as chat does for stopped replies.
    fn account_for_partial_output(&mut self, column: &ArenaColumn) {
        if matches!(
            self.status,
            MessageStatus::Cancelled | MessageStatus::Error(_)
        ) {
            let resolved =
                resolve_partial_usage(self.usage, &column.content, column.reasoning.as_deref());
            if resolved != self.usage {
                self.usage = resolved;
                // Both were derived from the usage that was just replaced.
                self.cost_usd = None;
                let output_tokens = if column.generated_image_count() > 0 {
                    0
                } else {
                    resolved.map_or(0, |u| u.output_tokens)
                };
                self.latency = self
                    .latency
                    .map(|l| ResponseLatency::from_metrics(l.ttft_ms, l.total_ms, output_tokens));
            }
        }
        if self.cost_usd.is_none()
            && let Some(usage) = self.usage
        {
            let images = column.generated_image_count();
            self.cost_usd = match self.pricing {
                // `pricing` is a text token rate and does not cover images.
                Some(pricing) if images == 0 => Some(pricing.estimate_cost_usd(&usage)),
                _ => estimate_cost_with_images(
                    column.provider_kind,
                    &column.model_id,
                    &usage,
                    images,
                ),
            };
        }
    }
}

async fn finish_arena_column(
    state: &Arc<EngineState>,
    mut completion: ArenaColumnCompletion,
    guard: &mut ArenaColumnGuard,
) {
    let session_id = completion.session_id;
    let column_index = completion.column_index;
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
            .and_then(|mut arenas| {
                let run = arenas.get_mut(&session_id)?;
                if let Some(col) = run.session.columns.get_mut(column_index) {
                    completion.account_for_partial_output(col);
                    col.usage = completion.usage;
                    col.latency = completion.latency;
                    col.cost_usd = completion.cost_usd;
                    col.status = completion.status.clone();
                }
                run.remaining_columns = run.remaining_columns.saturating_sub(1);
                let all_terminal = run.session.columns.iter().all(|c| {
                    !matches!(c.status, MessageStatus::Pending | MessageStatus::Streaming)
                });
                let is_last = run.remaining_columns == 0 || all_terminal;
                Some((run.session.clone(), is_last))
            })
            .map_or((None, false), |(session, is_last)| (Some(session), is_last))
    };
    let ArenaColumnCompletion {
        usage,
        latency,
        cost_usd,
        status,
        ..
    } = completion;
    guard.finished = true;

    let mut saved_ok = false;
    let mut col_cost_meta = None;
    let mut session_has_usage = false;
    if let Some(sess) = snapshot {
        session_has_usage = sess.columns.iter().any(|c| c.usage.is_some());
        col_cost_meta = sess.columns.get(column_index).map(|c| {
            (
                c.provider_kind,
                c.model_id.clone(),
                c.generated_image_count(),
                sess.created_at,
            )
        });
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
    // Drop the run only after its final snapshot is stored. Until then, a winner
    // pick must still find `persist_lock` and wait, or this snapshot, taken before
    // the pick, would erase it.
    if is_last_column && let Ok(mut arenas) = state.active_arenas.lock() {
        arenas.remove(&session_id);
        state.sync_active_arena_count(arenas.len());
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
        if let (Some(col_usage), Some((provider_kind, model_id, image_count, created_at))) =
            (usage, col_cost_meta)
        {
            state
                .record_incremental_cost(
                    provider_kind,
                    &model_id,
                    col_usage,
                    image_count,
                    cost_usd,
                    created_at,
                )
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
    // Hold the run's lock across the write, so a finishing column stores its
    // snapshot either before the pick or with the pick already in it.
    let persist_lock = state.arena_persist_lock(session_id);
    let _persist_guard = match persist_lock.as_ref() {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };

    // Only the winner is written: other columns may still be streaming, and their
    // stored state belongs to `finish_arena_column`.
    let store = Arc::clone(&state.store);
    let res =
        tokio::task::spawn_blocking(move || store.set_arena_winner(session_id, column_index)).await;
    if matches!(res, Ok(Ok(())))
        && let Ok(mut arenas) = state.active_arenas.lock()
        && let Some(run) = arenas.get_mut(&session_id)
    {
        run.session.winner = Some(column_index);
    }
    drop(_persist_guard);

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

    /// Returns the write lock of a live Arena run, or `None` once its final
    /// snapshot is stored.
    fn arena_persist_lock(&self, session_id: ArenaSessionId) -> Option<Arc<AsyncMutex<()>>> {
        self.active_arenas
            .lock()
            .ok()?
            .get(&session_id)
            .map(|run| Arc::clone(&run.persist_lock))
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

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine_state;
    use super::*;
    use shale_core::{
        Attachment, AttachmentId, AttachmentKind, ModelParams, ProviderKind,
        estimate_cost_for_model,
    };

    #[test]
    fn failed_image_column_is_priced_per_image_not_at_the_text_rate() {
        let mut column = ArenaColumn::new(ProviderKind::OpenAi, "dall-e-3", ModelParams::default());
        column.attachments.push(Attachment {
            id: AttachmentId::new(),
            name: "generated-1.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 3,
            path: None,
            data_base64: Some("AAAA".into()),
        });
        let mut completion = ArenaColumnCompletion {
            session_id: ArenaSessionId::new(),
            column_index: 0,
            usage: Some(TokenUsage::default()),
            latency: None,
            cost_usd: None,
            pricing: Some(ModelPricing::new(1.0, 1.0)),
            status: MessageStatus::Error("connection lost".into()),
        };
        completion.account_for_partial_output(&column);
        assert_eq!(completion.cost_usd, Some(0.04));
    }

    /// Stores and registers a live two-column run: column 0 is complete and
    /// column 1 is streaming, with text that has not reached SQLite yet.
    fn register_live_run(state: &Arc<EngineState>) -> ArenaSessionId {
        let column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        let mut session = ArenaSession::new("Compare", vec![column.clone(), column]).unwrap();
        session.append_delta(0, "Fast answer", None).unwrap();
        session.columns[0].status = MessageStatus::Complete;
        state.store.save_arena_session(&session).unwrap();
        session
            .append_delta(1, "Slow answer, cut short", Some("Some reasoning"))
            .unwrap();

        let session_id = session.id;
        state.active_arenas.lock().unwrap().insert(
            session_id,
            ArenaRun {
                session,
                cancel: CancellationToken::new(),
                remaining_columns: 1,
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        session_id
    }

    fn completion(session_id: ArenaSessionId, status: MessageStatus) -> ArenaColumnCompletion {
        ArenaColumnCompletion {
            session_id,
            column_index: 1,
            usage: None,
            latency: Some(ResponseLatency::from_metrics(100, 1_100, 0)),
            cost_usd: None,
            pricing: None,
            status,
        }
    }

    fn column_guard(state: &Arc<EngineState>, session_id: ArenaSessionId) -> ArenaColumnGuard {
        ArenaColumnGuard::new(Arc::clone(state), session_id, 1)
    }

    #[tokio::test]
    async fn winner_pick_does_not_store_columns_that_are_still_streaming() {
        let (state, _rx) = test_engine_state();
        let session_id = register_live_run(&state);
        let before = state.store.load_arena_session(session_id).unwrap();

        handle_pick_arena_winner(&state, session_id, 0).await;

        let after = state.store.load_arena_session(session_id).unwrap();
        assert_eq!(after.winner, Some(0));
        assert_eq!(
            after.columns, before.columns,
            "a winner pick must not write column snapshots"
        );
    }

    /// Runs a pick and the last column's finish with a fixed interleaving: the
    /// only blocking thread is held, so whichever future is polled first queues
    /// its SQLite write while the other one arrives.
    fn race_pick_against_last_finish(pick_first: bool) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (state, _rx) = test_engine_state();
            let session_id = register_live_run(&state);
            let (release, held) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || held.recv());

            let mut guard = column_guard(&state, session_id);
            let mut finish = Box::pin(finish_arena_column(
                &state,
                completion(session_id, MessageStatus::Complete),
                &mut guard,
            ));
            let mut pick = Box::pin(handle_pick_arena_winner(&state, session_id, 0));
            if pick_first {
                assert!(futures::poll!(pick.as_mut()).is_pending());
                assert!(futures::poll!(finish.as_mut()).is_pending());
            } else {
                assert!(futures::poll!(finish.as_mut()).is_pending());
                assert!(futures::poll!(pick.as_mut()).is_pending());
            }
            assert!(
                state
                    .active_arenas
                    .lock()
                    .unwrap()
                    .contains_key(&session_id),
                "the run must stay registered until its final snapshot is stored"
            );

            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            tokio::join!(finish, pick);

            let saved = state.store.load_arena_session(session_id).unwrap();
            assert_eq!(saved.winner, Some(0), "pick_first={pick_first}");
            assert!(
                saved
                    .columns
                    .iter()
                    .all(|c| c.status == MessageStatus::Complete),
                "pick_first={pick_first}: {:?}",
                saved.columns
            );
            assert_eq!(saved.columns[1].content, "Slow answer, cut short");
            assert!(state.active_arenas.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn winner_and_last_column_both_survive_when_the_pick_comes_first() {
        race_pick_against_last_finish(true);
    }

    #[test]
    fn winner_and_last_column_both_survive_when_the_column_finishes_first() {
        race_pick_against_last_finish(false);
    }

    #[tokio::test]
    async fn stopped_and_failed_columns_are_priced_from_partial_output() {
        let discovered = ModelPricing::new(1_000.0, 2_000.0);
        for status in [
            MessageStatus::Cancelled,
            MessageStatus::Error("connection reset".into()),
        ] {
            for pricing in [None, Some(discovered)] {
                let (state, _rx) = test_engine_state();
                let session_id = register_live_run(&state);
                let mut done = completion(session_id, status.clone());
                done.pricing = pricing;
                finish_arena_column(&state, done, &mut column_guard(&state, session_id)).await;

                let saved = state.store.load_arena_session(session_id).unwrap();
                let column = &saved.columns[1];
                assert_eq!(column.status, status);
                let usage = column.usage.expect("estimated usage");
                assert!(usage.reasoning_tokens > 0);
                assert!(usage.output_tokens > usage.reasoning_tokens);
                let expected_cost = match pricing {
                    Some(p) => p.estimate_cost_usd(&usage),
                    None => {
                        estimate_cost_for_model(ProviderKind::OpenAi, "gpt-4o", &usage).unwrap()
                    }
                };
                assert!(expected_cost > 0.0);
                assert!((column.cost_usd.unwrap() - expected_cost).abs() < 1e-12);
                let latency = column.latency.unwrap();
                assert_eq!(latency.ttft_ms, 100);
                assert!((latency.tokens_per_sec - usage.output_tokens as f64).abs() < 1e-9);

                let summary = state.store.compute_cost_summary().unwrap();
                assert_eq!(summary.total_requests, 1);
                assert!((summary.total_cost_usd - expected_cost).abs() < 1e-12);
            }
        }
    }

    #[test]
    fn column_without_output_or_with_reported_usage_is_not_estimated() {
        let mut column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4o", ModelParams::default());
        let mut done = completion(ArenaSessionId::new(), MessageStatus::Cancelled);
        done.account_for_partial_output(&column);
        assert_eq!((done.usage, done.cost_usd), (None, None));

        column.content = "Partial".into();
        let reported = TokenUsage {
            input_tokens: 10,
            output_tokens: 99,
            ..TokenUsage::default()
        };
        done.usage = Some(reported);
        done.cost_usd = Some(0.5);
        done.account_for_partial_output(&column);
        assert_eq!((done.usage, done.cost_usd), (Some(reported), Some(0.5)));
    }
}
