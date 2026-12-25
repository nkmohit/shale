use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use shale_core::{
    ArenaColumn, ArenaContext, ArenaRequest, ArenaSession, ArenaSessionId, ArenaTarget,
    ConversationId, CoreEvent, GenerationMeter, ImageTokenRule, LOCAL_PRIVATE_PRESET_ID,
    MAX_ARENA_COLUMNS, Message, MessageId, MessageStatus, ModelPricing, NoticeScope,
    NotificationLevel, ProviderConfig, ProviderId, RatedReply, ReplyPricing, RequestLimits,
    ResponseLatency, StreamErrorKind, TokenUsage, WindowId, clean_imported_messages,
    estimate_cost_with_images,
};
use shale_mcp::{ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, PromptReuse, ProviderError, coalesce_stream,
};
use shale_store::StoreError;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::assistant_stream::{omit_images_for_text_only_model, remove_tool_images};
use super::conversations::emit_stored_conversation;
use super::folder_setup::with_folder_setup;
use super::image_metadata::clean_history_images;
use super::images::{
    OmittedImage, SmallerImage, fit_history_images, fit_request, omit_oldest_images, sent_images,
};
use super::knowledge::{KnowledgeContext, retrieve_knowledge_context};
use super::local_runtime::local_prompt_tokens;
use super::notices::with_notice_scope;
use super::streaming::next_stream_event;
use super::turns::{classify_provider_error, resolve_partial_usage, status_for_finish};
use super::*;

pub(super) struct ArenaRun {
    /// Window that started the run and that alone may replace it.
    window_id: WindowId,
    pub(super) session: ArenaSession,
    pub(super) cancel: CancellationToken,
    /// Child tokens of `cancel`, indexed like the session's columns.
    column_cancels: Vec<CancellationToken>,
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
        window_id: WindowId::new(),
        remaining_columns: session.columns.len(),
        cancel: CancellationToken::new(),
        column_cancels: session
            .columns
            .iter()
            .map(|_| CancellationToken::new())
            .collect(),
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
                    generation: GenerationMeter::default(),
                    input_estimate: None,
                    reply_pricing: None,
                    status: MessageStatus::Error(STREAM_PANIC_ERROR.to_owned()),
                    error_kind: Some(StreamErrorKind::Other),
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
    // A window that missed the end of the run still offers Stop for it. Tell it again.
    if !state.is_arena_session_active(session_id) {
        state.emit(CoreEvent::ArenaRunEnded { session_id });
    }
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

/// Whether the chat may only be sent to this computer or the local network.
async fn is_local_only_chat(state: &Arc<EngineState>, conversation_id: ConversationId) -> bool {
    let store = Arc::clone(&state.store);
    tokio::task::spawn_blocking(move || {
        // If the chat cannot be read, `load_arena_history` reports it and nothing is sent.
        let Ok(conversation) = store.get_conversation(conversation_id) else {
            return false;
        };
        if let Some(params) = conversation.model_params {
            return params.local_only;
        }
        // After an import or a move into a folder, the chat has only its preset until the next
        // turn.
        let Some(preset_id) = conversation.preset_id else {
            return false;
        };
        match store.get_preset(preset_id) {
            Ok(preset) => preset.stays_local(),
            Err(StoreError::NotFound { .. }) => preset_id == LOCAL_PRIVATE_PRESET_ID,
            Err(err) => {
                tracing::warn!(error = %err, "could not read the preset of a chat, so it stays local");
                true
            }
        }
    })
    .await
    .unwrap_or(true)
}

/// Decides which card a column goes to. The second value says whether the user has to agree
/// first, because the chat in `context` ran locally and the card is hosted.
///
/// An image model gets only the prompt, not the chat.
async fn choose_column_provider(
    state: &EngineState,
    context: Option<ArenaContext>,
    target: &ArenaTarget,
) -> Result<(Option<ProviderId>, bool), String> {
    let (id, kind, local_only) = (
        target.provider_id,
        target.provider_kind,
        target.params.local_only,
    );
    match context {
        Some(context) if !state.is_image_output_model(id, kind, &target.model_id) => {
            let (id, _, leaves_device) = state
                .choose_provider_and_ask(context.conversation_id, id, kind, local_only)
                .await?;
            Ok((id, leaves_device))
        }
        _ => Ok((state.choose_provider(id, kind, local_only).await?, false)),
    }
}

/// Adds what the chat that `session` continues has from its folder to the request of a column.
/// The stored column keeps its own parameters.
async fn add_folder_setup(
    state: &Arc<EngineState>,
    session: &ArenaSession,
    target: &mut ArenaTarget,
) -> Result<(), String> {
    let Some(context) = session.context else {
        return Ok(());
    };
    let store = Arc::clone(&state.store);
    let conversation =
        tokio::task::spawn_blocking(move || store.get_conversation(context.conversation_id))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| err.to_string())?;
    target.params =
        with_folder_setup(state, &conversation, std::mem::take(&mut target.params)).await;
    Ok(())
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
            let state = Arc::clone(state);
            tokio::task::spawn_blocking(move || {
                let tree = state.load_tree_blocking(conversation_id)?;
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
    if history.iter().any(|m| !m.attachments.is_empty()) {
        // Hydrate lazy attachment blobs for the active path, and strip metadata
        // left in images stored by older versions or imports.
        let task_state = Arc::clone(state);
        let (cleaned, omitted) = tokio::task::spawn_blocking(move || {
            task_state
                .store
                .hydrate_messages(&mut history)
                .map_err(|err| format!("Could not load attachments: {err}"))?;
            let omitted = clean_history_images(&mut history);
            task_state.cache_cleaned_images(conversation_id, &history);
            Ok::<_, String>((history, omitted))
        })
        .await
        .map_err(|err| format!("Could not remove image metadata: {err}"))??;
        state.notify_images_not_sent(&omitted);
        history = cleaned;
    }
    Ok(history)
}

pub(super) async fn handle_run_arena(
    state: &Arc<EngineState>,
    window_id: WindowId,
    prompt: String,
    mut targets: Vec<ArenaTarget>,
    context: Option<ArenaContext>,
    may_leave_device: &[usize],
) {
    if targets.is_empty() || targets.len() > MAX_ARENA_COLUMNS {
        state.notify(
            NotificationLevel::Warning,
            "Invalid Arena Request",
            format!("Arena requires between 1 and {MAX_ARENA_COLUMNS} model targets."),
        );
        return;
    }

    // The columns get the messages of the chat, so its promise to stay local holds for them.
    if let Some(context) = context
        && is_local_only_chat(state, context.conversation_id).await
    {
        for target in &mut targets {
            target.params.local_only = true;
        }
    }

    // An unclear column holds back only itself: it keeps its ID, is refused again when it starts
    // and shows the reason. If no column has a card, nothing runs and the prompt goes back.
    let mut refused = Vec::new();
    let mut leaving = Vec::new();
    for (index, target) in targets.iter_mut().enumerate() {
        match choose_column_provider(state, context, target).await {
            Ok((id, leaves_device)) => {
                target.provider_id = id;
                if leaves_device {
                    leaving.push(index);
                }
            }
            Err(reason) => {
                // Without this, a card added in the meantime could take a column that named none.
                target.provider_id.get_or_insert(ProviderId::UNRESOLVED);
                refused.push(format!(
                    "Column {} ({}): {reason}",
                    index + 1,
                    target.model_id
                ));
            }
        }
    }
    if refused.len() == targets.len() {
        state.emit(CoreEvent::ArenaPromptReturned { window_id, prompt });
        state.ask_for_provider(refused.join("\n"));
        return;
    }
    // The question names every hosted column, because the next answer replaces the earlier one.
    if let Some(context) = context
        && leaving
            .iter()
            .any(|index| !may_leave_device.contains(index))
    {
        state.emit(CoreEvent::ArenaPromptReturned {
            window_id,
            prompt: prompt.clone(),
        });
        state.emit(CoreEvent::ArenaLeavesDevice {
            window_id,
            request: ArenaRequest::Run {
                conversation_id: context.conversation_id,
                prompt,
            },
            columns: leaving,
        });
        return;
    }

    let columns: Vec<ArenaColumn> = targets
        .iter()
        .map(|t| ArenaColumn {
            provider_id: t.provider_id,
            ..ArenaColumn::new(t.provider_kind, t.model_id.clone(), t.params.clone())
        })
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

    for target in &mut targets {
        if let Err(err) = add_folder_setup(state, &session, target).await {
            state.notify(NotificationLevel::Error, "Arena Error", err);
            return;
        }
    }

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

    // Atomically cancel this window's previous Arena run, register the new session,
    // and emit ArenaStarted before superseded columns can finish and emit ArenaColumnFinished.
    if let Ok(mut guard) = state.active_arenas.lock() {
        for run in guard.values().filter(|run| run.window_id == window_id) {
            run.cancel.cancel();
        }
        guard.insert(
            session_id,
            ArenaRun {
                window_id,
                session: session.clone(),
                cancel,
                column_cancels: column_cancels.clone(),
                remaining_columns: requests.len(),
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        state.sync_active_arena_count(guard.len());
        state.emit(CoreEvent::ArenaStarted {
            window_id,
            session: Box::new(session),
        });
    }

    // Spawn up to 4 concurrent streaming column tasks, each with its own 8 ms coalescer.
    for (request, col_cancel) in requests.into_iter().zip(column_cancels) {
        tokio::spawn(with_notice_scope(
            NoticeScope::Window(window_id),
            run_arena_column(Arc::clone(state), request, col_cancel),
        ));
    }
}

/// Runs one column of an Arena session again. The other columns keep their answers or streams.
pub(super) async fn handle_retry_arena_column(
    state: &Arc<EngineState>,
    window_id: WindowId,
    session_id: ArenaSessionId,
    column_index: usize,
    mut target: ArenaTarget,
    may_leave_device: bool,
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
    // The column gets the messages of the chat, so the promise that the chat makes now holds.
    if let Some(context) = stored.context
        && is_local_only_chat(state, context.conversation_id).await
    {
        target.params.local_only = true;
    }
    // Checked before anything changes, so that a column whose provider is unclear keeps its answer.
    match choose_column_provider(state, stored.context, &target).await {
        Ok((_, true)) if !may_leave_device => {
            state.emit(CoreEvent::ArenaLeavesDevice {
                window_id,
                request: ArenaRequest::Retry { session_id },
                columns: vec![column_index],
            });
            return;
        }
        Ok((id, _)) => target.provider_id = id,
        Err(reason) => {
            state.ask_for_provider(format!("{}: {reason}", target.model_id));
            return;
        }
    }
    let history = match load_arena_history(state, &stored).await {
        Ok(history) => Arc::new(history),
        Err(err) => {
            state.notify(NotificationLevel::Error, "Arena Retry", err);
            return;
        }
    };
    let mut request_target = target.clone();
    if let Err(err) = add_folder_setup(state, &stored, &mut request_target).await {
        state.notify(NotificationLevel::Error, "Arena Retry", err);
        return;
    }

    let cleared_winner = stored.winner == Some(column_index);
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
                window_id,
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
                run.session.columns[column_index].provider_id = target.provider_id;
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

    let request = ArenaColumnRequest::new(&session, column_index, &history, request_target);
    let store = Arc::clone(&state.store);
    // The rating was for the answer that is gone now.
    let reply = RatedReply::ArenaColumn {
        session_id,
        column_index,
    };
    let saved = tokio::task::spawn_blocking(move || {
        store.set_reply_rating(reply, None)?;
        store.save_arena_session(&session)
    });
    match saved.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => state.report_persistence_error("Failed to persist Arena session", err),
        Err(err) => state.report_persistence_error("Arena session persistence task failed", err),
    }
    state.emit(CoreEvent::ReplyRated {
        reply,
        rating: None,
    });
    state.dispatch_rating_summary();
    if cleared_winner {
        state.emit_arena_leaderboard().await;
    }
    tokio::spawn(with_notice_scope(
        NoticeScope::Window(window_id),
        run_arena_column(Arc::clone(state), request, col_cancel),
    ));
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
    let running = state.running_work.begin();
    let ArenaColumnRequest {
        session_id,
        column_index,
        history,
        mut target,
        knowledge,
    } = request;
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
                generation: GenerationMeter::default(),
                input_estimate: None,
                reply_pricing: None,
                status: MessageStatus::Cancelled,
                error_kind: None,
            },
            &mut guard,
        )
        .await;
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(
            target.provider_id,
            target.provider_kind,
            target.params.local_only,
        )
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let (status, error_kind) = if cancel.is_cancelled() {
                (MessageStatus::Cancelled, None)
            } else {
                let kind =
                    StreamErrorKind::classify_legacy_message(&err, Some(target.provider_kind));
                (MessageStatus::Error(err), Some(kind))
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
                    generation: GenerationMeter::default(),
                    input_estimate: None,
                    reply_pricing: None,
                    status,
                    error_kind,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };

    let image_output = state.is_image_output_model(
        Some(resolved_cfg.id),
        target.provider_kind,
        &target.model_id,
    );
    let mut messages = history.as_ref().clone();
    if image_output {
        // As in Chat, only the prompt is sent.
        messages.drain(..messages.len().saturating_sub(1));
        target.params.system_prompt = None;
    }
    let request_limits = shale_core::request_limits(
        resolved_cfg.kind,
        &resolved_cfg.base_url,
        state.cached_context_window(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ),
    );
    let images_ready = prepare_arena_images(
        &state,
        (&resolved_cfg, request_limits),
        &target.model_id,
        &mut messages,
        &cancel,
    )
    .await;

    let mut passages = KnowledgeContext::default();
    if let Some((conversation_id, message_id)) = knowledge.filter(|_| !image_output) {
        // Collects the sources of the answer under the ID that it gets in the conversation.
        let mut answer = Message::assistant(
            conversation_id,
            None,
            target.provider_kind,
            target.model_id.clone(),
            "",
            MessageStatus::Streaming,
        );
        answer.id = message_id;
        // Returns early only when cancelled, which the check below handles.
        passages = retrieve_knowledge_context(
            &state,
            &resolved_cfg,
            &mut answer,
            &history,
            target.params.local_only,
            &cancel,
            &AtomicBool::new(false),
        )
        .await
        .unwrap_or_default();
        if !answer.citations.is_empty()
            && let Ok(mut arenas) = state.active_arenas.lock()
            && let Some(column) = arenas
                .get_mut(&session_id)
                .and_then(|run| run.session.columns.get_mut(column_index))
        {
            column.citations = answer.citations;
        }
    }

    let images_ready = if cancel.is_cancelled() {
        Err(MessageStatus::Cancelled)
    } else {
        images_ready.map_err(MessageStatus::Error)
    };
    let ArenaImages {
        mut left_out,
        smaller,
    } = match images_ready {
        Ok(images) => images,
        Err(status) => {
            let error_kind =
                matches!(status, MessageStatus::Error(_)).then_some(StreamErrorKind::Other);
            finish_arena_column(
                &state,
                ArenaColumnCompletion {
                    session_id,
                    column_index,
                    usage: None,
                    latency: None,
                    cost_usd: None,
                    pricing: None,
                    reply_pricing: None,
                    generation: GenerationMeter::default(),
                    input_estimate: None,
                    status,
                    error_kind,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };

    let local_runtime = state
        .local_runtime(&resolved_cfg, &client, &target.model_id)
        .await;
    // Earlier tool results are trimmed to this model's context window, as in chat.
    let tool_output_budget = state.config.tool_output_budget.unwrap_or_else(|| {
        ToolOutputBudget::for_context_window(state.cached_context_window(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
    });
    // The Arena sends no images from tools, so they must take nothing from the budget.
    remove_tool_images(&mut messages);
    apply_tool_output_budget(&mut messages, tool_output_budget);
    clean_imported_messages(&mut messages);
    passages.add_to_request(&mut messages);
    let input_estimate = estimate_input_tokens(
        &messages,
        target.params.system_prompt.as_deref(),
        ImageTokenRule::for_model(target.provider_kind, &target.model_id),
    );
    let mut req = ChatRequest::new(target.model_id.clone(), messages, target.params.clone())
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_local_runtime(local_runtime.num_ctx, local_runtime.keep_loaded)
        .with_response_header_timeout(state.response_header_timeout())
        .with_discovered_max_output_tokens(state.cached_max_output_tokens(
            Some(resolved_cfg.id),
            target.provider_kind,
            &target.model_id,
        ))
        .with_image_output(image_output);
    left_out.extend(fit_request(&mut req, request_limits));
    state.report_left_out_images(&left_out, request_limits, target.provider_kind);
    // Only now is it known which of them are sent.
    state.report_smaller_history_images(smaller, &left_out);
    let sent_tokens = local_prompt_tokens(resolved_cfg.kind, &req);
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
                    generation: GenerationMeter::default(),
                    input_estimate: None,
                    reply_pricing: None,
                    status: MessageStatus::Cancelled,
                    error_kind: None,
                },
                &mut guard,
            )
            .await;
            return;
        }
        Err(err) => {
            let (status, error_kind) = if cancel.is_cancelled() {
                (MessageStatus::Cancelled, None)
            } else {
                let kind = classify_provider_error(&err, &resolved_cfg);
                (MessageStatus::Error(err.to_string()), Some(kind))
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
                    generation: GenerationMeter::default(),
                    input_estimate: None,
                    reply_pricing: None,
                    status,
                    error_kind,
                },
                &mut guard,
            )
            .await;
            return;
        }
    };
    state.notify_ignored_params(&*client, &target.model_id, &target.params);

    let pricing = state.cached_pricing(&resolved_cfg, target.provider_kind, &target.model_id);
    let reply_pricing = state.reply_pricing(&resolved_cfg, &target.model_id);
    let coalesce_cfg = CoalesceConfig::new(target.provider_kind, &target.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(pricing)
        .with_started_at(started);
    let mut stream = coalesce_stream(running.note_data_from(part_stream), coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;
    let mut final_cost = None;
    let mut finish_reason = None;
    let mut generation = GenerationMeter::default();

    let (status, error_kind) = loop {
        let item = match next_stream_event(&mut stream, &cancel).await {
            Some(item) => item,
            None if cancel.is_cancelled() => break (MessageStatus::Cancelled, None),
            None => break (status_for_finish(finish_reason.as_ref()), None),
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                generation.record_delta(
                    started.elapsed().as_millis() as u64,
                    !delta.text.is_empty(),
                    delta.reasoning.as_deref().is_some_and(|r| !r.is_empty()),
                );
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
                finish_reason = Some(summary.finish_reason);
            }
            Ok(
                CoalescedEvent::ToolCall { .. }
                | CoalescedEvent::WebResults
                | CoalescedEvent::WebCitation(_)
                | CoalescedEvent::ReplayState { .. },
            ) => {}
            Ok(CoalescedEvent::TextWasReasoning) => {
                generation.record_text_was_reasoning();
                if let Ok(mut arenas) = state.active_arenas.lock()
                    && let Some(run) = arenas.get_mut(&session_id)
                {
                    run.session.move_text_to_reasoning(column_index);
                }
                state.emit(CoreEvent::ArenaTextWasReasoning {
                    session_id,
                    column_index,
                });
            }
            Err(ProviderError::Cancelled) => break (MessageStatus::Cancelled, None),
            Err(_) if cancel.is_cancelled() => break (MessageStatus::Cancelled, None),
            Err(err) => {
                let kind = classify_provider_error(&err, &resolved_cfg);
                break (MessageStatus::Error(err.to_string()), Some(kind));
            }
        }
    };
    let early_stop_notice = match &status {
        MessageStatus::EndedEarly(reason) => {
            Some(format!("{}: {}", target.model_id, reason.notice()))
        }
        _ => None,
    };

    if matches!(status, MessageStatus::Complete) {
        state
            .warn_about_lost_prompt(
                ConversationId::new(),
                &resolved_cfg,
                client.as_ref(),
                &target.model_id,
                sent_tokens,
                final_usage,
            )
            .await;
    }

    // A lane that failed before its first token has no latency worth showing.
    let failed_without_output =
        matches!(status, MessageStatus::Error(_)) && generation.first_delta_ms().is_none();
    // Without a summary from the stream, use what this loop observed.
    let latency = final_latency.or_else(|| {
        if failed_without_output {
            return None;
        }
        let total_ms = started.elapsed().as_millis() as u64;
        Some(ResponseLatency::from_generation(
            generation.first_delta_ms().unwrap_or(total_ms),
            total_ms,
            // A picture has no speed.
            final_usage
                .filter(|_| !image_output)
                .and_then(|u| generation.sample(&u)),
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
            generation,
            input_estimate: Some(input_estimate),
            reply_pricing,
            status,
            error_kind,
        },
        &mut guard,
    )
    .await;

    if let Some(notice) = early_stop_notice {
        state.notify(
            NotificationLevel::Warning,
            "Arena Reply Stopped Early",
            notice,
        );
    }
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
    /// When output arrived, to time a reply whose tokens have to be estimated.
    generation: GenerationMeter,
    /// Estimated input tokens of the request, once the provider has accepted it.
    input_estimate: Option<u64>,
    /// Price of the server the column ran on, if that and not the model decides it.
    reply_pricing: Option<ReplyPricing>,
    status: MessageStatus,
    error_kind: Option<StreamErrorKind>,
}

/// What [`prepare_arena_images`] changed, for the notices.
#[derive(Default)]
struct ArenaImages {
    left_out: Vec<OmittedImage>,
    smaller: Vec<SmallerImage>,
}

/// Makes the images in `messages` fit the model of one column, as in chat.
async fn prepare_arena_images(
    state: &Arc<EngineState>,
    (provider, request_limits): (&ProviderConfig, RequestLimits),
    model_id: &str,
    messages: &mut Vec<Message>,
    cancel: &CancellationToken,
) -> Result<ArenaImages, String> {
    if messages.iter().all(|m| m.attachments.is_empty()) {
        return Ok(ArenaImages::default());
    }
    let vision_support = state.vision_support(provider, model_id).await;
    if vision_support == Some(false) {
        let omitted = omit_images_for_text_only_model(messages);
        if omitted > 0 {
            state.notify(
                NotificationLevel::Warning,
                "Images Not Sent",
                format!("{model_id} does not accept images, so {omitted} image(s) were left out."),
            );
        }
    }
    let context_window = state.cached_context_window(Some(provider.id), provider.kind, model_id);
    let (kind, base_url) = (provider.kind, provider.base_url.clone());
    let pdf_model_id = model_id.to_owned();
    let mut history = std::mem::take(messages);
    let fit_cancel = cancel.clone();
    let (history, fitted, left_out, pdf_notices) = tokio::task::spawn_blocking(move || {
        let pdf_notices = super::attachments::prepare_history_pdfs(
            &mut history,
            kind,
            &base_url,
            &pdf_model_id,
            context_window,
            vision_support,
        );
        let image_count_limit = RequestLimits {
            max_body_bytes: None,
            ..request_limits
        };
        let left_out = omit_oldest_images(&mut history, image_count_limit, 0);
        let limits = shale_providers::image_limits_for_request(
            kind,
            &base_url,
            sent_images(&history).images,
        );
        let fitted = fit_history_images(&mut history, limits, &fit_cancel);
        (history, fitted, left_out, pdf_notices)
    })
    .await
    .map_err(|err| format!("Could not prepare image attachments: {err}"))?;
    *messages = history;
    state.notify_images_not_sent(&fitted.omitted);
    for notice in pdf_notices {
        state.notify(NotificationLevel::Warning, notice.title, notice.message);
    }
    Ok(ArenaImages {
        left_out,
        smaller: fitted.smaller,
    })
}

/// Estimates what a request bills as input: every message sent, which already hold any local
/// knowledge, plus the system prompt.
fn estimate_input_tokens(
    messages: &[Message],
    system_prompt: Option<&str>,
    image_rule: ImageTokenRule,
) -> u64 {
    let history = messages.iter().fold(0_usize, |total, message| {
        total.saturating_add(shale_core::estimate_message_tokens_for(message, image_rule))
    });
    history.saturating_add(system_prompt.map_or(0, shale_core::estimate_tokens)) as u64
}

impl ArenaColumnCompletion {
    /// Fills in what a stopped or failed stream never reported.
    ///
    /// Most providers send usage only at the end of a stream, so a column that
    /// was cut short is billed but arrives here without usage or cost. Estimate
    /// the output from the partial text in `column`, as chat does for stopped
    /// replies, and the input from the request: every column sends the whole
    /// conversation, so that is often most of its cost.
    fn account_for_partial_output(&mut self, column: &ArenaColumn) {
        if matches!(
            self.status,
            MessageStatus::Cancelled | MessageStatus::Error(_)
        ) {
            let mut resolved =
                resolve_partial_usage(self.usage, &column.content, column.reasoning.as_deref());
            // An accepted request is billed for its input even when it is stopped before the first
            // token. One that fails before any output is usually not billed at all.
            if resolved.is_none() && matches!(self.status, MessageStatus::Cancelled) {
                resolved = self.input_estimate.map(|_| TokenUsage::default());
            }
            if let (Some(usage), Some(input_tokens)) = (&mut resolved, self.input_estimate)
                && usage.input_tokens == 0
                && usage.cached_tokens == 0
                && usage.cache_creation_tokens == 0
            {
                usage.input_tokens = input_tokens;
                usage.provider_cost_usd = None;
            }
            if resolved != self.usage {
                self.usage = resolved;
                // Both were derived from the usage that was just replaced.
                self.cost_usd = None;
                let sample = resolved
                    .filter(|_| column.generated_image_count() == 0)
                    .and_then(|u| self.generation.sample_estimated(&u));
                self.latency = self
                    .latency
                    .map(|l| ResponseLatency::from_generation(l.ttft_ms, l.total_ms, sample));
            }
        }
        if let Some(cost) = self.usage.as_ref().and_then(TokenUsage::billed_cost_usd) {
            self.cost_usd = Some(cost);
        } else if let Some(pricing) = self.reply_pricing {
            self.cost_usd = self.usage.and_then(|usage| pricing.cost_usd(&usage, 1));
        } else if self.cost_usd.is_none()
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
                    col.pricing = completion.reply_pricing;
                    col.status = completion.status.clone();
                    col.error_kind = completion.error_kind.clone();
                }
                run.remaining_columns = run.remaining_columns.saturating_sub(1);
                let is_last = run.is_finished();
                Some((run.session.clone(), is_last))
            })
            .map_or((None, false), |(session, is_last)| (Some(session), is_last))
    };
    let ArenaColumnCompletion {
        usage,
        latency,
        cost_usd,
        reply_pricing,
        status,
        error_kind,
        ..
    } = completion;
    guard.finished = true;

    let mut saved_ok = false;
    let mut col_cost_meta = None;
    let mut session_has_usage = false;
    let mut session_has_winner = false;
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
        session_has_winner = sess.winner.is_some();
        col_cost_meta = sess.columns.get(column_index).map(|c| {
            let started_at = c.started_at.unwrap_or(sess.created_at);
            (
                c.provider_kind,
                c.model_id.clone(),
                c.generated_image_count(),
                started_at,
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
    // The run is dropped only after its final snapshot is stored, still under the persist lock, so
    // a winner pick or retry finds either the live session or the finished one.
    if let Ok(mut arenas) = state.active_arenas.lock() {
        if arenas.get(&session_id).is_some_and(ArenaRun::is_finished) {
            arenas.remove(&session_id);
            // Sent under the lock, so that a retry starting now reports its start after this.
            state.emit(CoreEvent::ArenaRunEnded { session_id });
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
        pricing: reply_pricing,
        status,
        error_kind,
    });

    if saved_ok {
        if let (Some(col_usage), Some((provider_kind, model_id, image_count, started_at))) =
            (usage, col_cost_meta)
        {
            state
                .record_incremental_cost(
                    provider_kind,
                    &model_id,
                    col_usage,
                    image_count,
                    cost_usd,
                    reply_pricing,
                    started_at,
                )
                .await;
        } else if is_last_column && session_has_usage {
            state.emit_cost_summary().await;
        }
        if is_last_column && session_has_winner {
            state.dispatch_arena_leaderboard();
        }
    }
}

pub(super) async fn handle_pick_arena_winner(
    state: &Arc<EngineState>,
    session_id: ArenaSessionId,
    column_index: usize,
    blind: bool,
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
    let res = tokio::task::spawn_blocking(move || {
        store.set_arena_winner(session_id, column_index, blind)?;
        store.load_arena_session(session_id)
    })
    .await;
    // A live run may hold answers that are not stored yet, so it is preferred over the stored one.
    let mut live = None;
    if matches!(res, Ok(Ok(_)))
        && let Ok(mut arenas) = state.active_arenas.lock()
        && let Some(run) = arenas.get_mut(&session_id)
    {
        run.session.winner = Some(column_index);
        run.session.winner_blind = blind;
        live = Some(run.session.clone());
    }
    drop(_persist_guard);

    match res {
        Ok(Ok(stored)) => {
            let session = live.unwrap_or(stored);
            state.emit(CoreEvent::ArenaWinnerPicked {
                session_id,
                column_index,
                blind,
            });
            state.emit_arena_leaderboard().await;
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
    // A pick moves the active leaf, so it must not overtake a message that waits for a compaction.
    state.enqueue_branch_switch_task(
        context.conversation_id,
        with_notice_scope(
            NoticeScope::Conversation(context.conversation_id),
            async move {
                add_arena_branches(&s, context.conversation_id, &session, activate).await;
            },
        ),
    );
}

/// Adds the prompt and completed columns of `session` that are not yet in the conversation as
/// sibling branches, and makes the branch through `activate` the active one if it is not already.
///
/// A reply streaming on another branch keeps running, as when the user switches branches: this
/// runs on the conversation's lane, so only the contents of that reply can change meanwhile, and
/// neither the store nor the cache update below touches them.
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
    let load_state = Arc::clone(state);
    let loaded = tokio::task::spawn_blocking(move || match cached {
        Some(tree) => Ok(tree),
        None => load_state.load_tree_blocking(conversation_id),
    })
    .await;
    let mut tree = match loaded {
        Ok(Ok(tree)) => tree,
        Ok(Err(err)) => return report(err.to_string()),
        Err(err) => return report(err.to_string()),
    };
    // Deletions run on the same lane, so none can happen between this check and the insert.
    let messages = {
        let Ok(deleted) = state.deleted_messages.lock() else {
            return;
        };
        let prompt_id = session.context.map(|context| context.user_message_id);
        if [prompt_id, activate]
            .iter()
            .flatten()
            .any(|id| deleted.contains(id))
        {
            if activate.is_some() {
                report("the message was deleted".into());
            }
            return;
        }
        session.branch_messages(tree.next_message_time(), |id| {
            tree.get(id).is_some() || deleted.contains(&id)
        })
    };
    let active_path: HashSet<MessageId> = tree.current_active_path().iter().map(|m| m.id).collect();
    let activate = activate.filter(|id| !active_path.contains(id));
    if messages.is_empty() && activate.is_none() {
        return;
    }
    // A chat without a recorded model follows its last answer. The picked answer must not take
    // that place: the user agreed to send this one run to a hosted model, not the chat.
    let conversation = tree.conversation();
    let followed_model = (activate.is_some()
        && conversation.model_binding.is_none()
        && conversation.preset_over_workspace().is_none())
    .then(|| tree.bound_model())
    .flatten();
    if let Err(err) = tree.insert_branches(messages.clone(), activate) {
        return report(err.to_string());
    }
    // Picking a winner again returns to the end of the branch that grew below it.
    let active_leaf = activate.and(tree.conversation().active_leaf);
    let store = Arc::clone(&state.store);
    let to_store = messages.clone();
    let records_model = followed_model.is_some();
    match tokio::task::spawn_blocking(move || {
        if let Some(model) = &followed_model {
            store.set_conversation_model(conversation_id, model)?;
        }
        store.insert_arena_branches(conversation_id, &to_store, active_leaf)
    })
    .await
    {
        // Applied in place because a chat stream may be updating the cached tree at the same time.
        Ok(Ok(updated_at)) => {
            state.insert_cached_branches(conversation_id, &messages, active_leaf, updated_at);
        }
        Ok(Err(err)) => return report(err.to_string()),
        Err(err) => return report(err.to_string()),
    }

    // No cost is recorded here: `finish_arena_column` already counted every column.
    state.emit(CoreEvent::BranchesAdded {
        conversation_id,
        messages,
        active_leaf,
    });
    if records_model {
        emit_stored_conversation(state, conversation_id).await;
    }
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
                self.emit(CoreEvent::ArenaRunEnded { session_id });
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
            blob_sha256: None,
        });
        let mut completion = ArenaColumnCompletion {
            session_id: ArenaSessionId::new(),
            column_index: 0,
            usage: Some(TokenUsage::default()),
            latency: None,
            cost_usd: None,
            pricing: Some(ModelPricing::new(1.0, 1.0)),
            reply_pricing: None,
            generation: GenerationMeter::default(),
            input_estimate: None,
            status: MessageStatus::Error("connection lost".into()),
            error_kind: None,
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
                window_id: WindowId::new(),
                session,
                cancel: CancellationToken::new(),
                column_cancels: vec![CancellationToken::new(); 2],
                remaining_columns: 1,
                persist_lock: Arc::new(AsyncMutex::new(())),
            },
        );
        session_id
    }

    #[tokio::test]
    async fn list_and_stop_report_what_is_really_running() {
        let (state, mut rx) = test_engine_state();
        let session_id = register_live_run(&state);
        // As if the first save had failed: the run still costs money, so it must be listed.
        state.store.delete_arena_session(session_id).unwrap();
        let window_id = WindowId::new();
        super::super::arena_history::handle_list_arena_sessions(&state, window_id, 10).await;
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(
            matches!(
                &events[..],
                [CoreEvent::ArenaSessionsListed { sessions, .. }]
                    if sessions.len() == 1 && sessions[0].id == session_id && sessions[0].is_running
            ),
            "{events:?}"
        );

        // A live run reports its own end, once its columns have stopped.
        dispatch_stop_arena(&state, session_id);
        assert!(rx.try_recv().is_err());
        assert!(
            state.active_arenas.lock().unwrap()[&session_id]
                .cancel
                .is_cancelled()
        );

        // A window that missed that end still offers Stop, and must learn that the run is over.
        state.active_arenas.lock().unwrap().clear();
        dispatch_stop_arena(&state, session_id);
        assert!(matches!(
            rx.try_recv(),
            Ok(CoreEvent::ArenaRunEnded { session_id: ended }) if ended == session_id
        ));
    }

    fn completion(session_id: ArenaSessionId, status: MessageStatus) -> ArenaColumnCompletion {
        let mut generation = GenerationMeter::default();
        generation.record_delta(100, false, true);
        generation.record_delta(1_100, true, false);
        ArenaColumnCompletion {
            session_id,
            column_index: 1,
            usage: None,
            latency: Some(ResponseLatency::from_metrics(100, 1_100, 0)),
            cost_usd: None,
            pricing: None,
            generation,
            input_estimate: None,
            reply_pricing: None,
            status,
            error_kind: None,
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

        handle_pick_arena_winner(&state, session_id, 0, false).await;

        let after = state.store.load_arena_session(session_id).unwrap();
        assert_eq!(after.winner, Some(0));
        assert!(!after.winner_blind);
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
            let mut pick = Box::pin(handle_pick_arena_winner(&state, session_id, 0, false));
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
                done.input_estimate = Some(5_000);
                finish_arena_column(&state, done, &mut column_guard(&state, session_id)).await;

                let saved = state.store.load_arena_session(session_id).unwrap();
                let column = &saved.columns[1];
                assert_eq!(column.status, status);
                let usage = column.usage.expect("estimated usage");
                assert!(usage.reasoning_tokens > 0);
                assert!(usage.output_tokens > usage.reasoning_tokens);
                assert_eq!(
                    usage.input_tokens, 5_000,
                    "the request's input is billed too"
                );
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

        // Only a stopped request that the provider had accepted is known to cost its input.
        let mut accepted = completion(ArenaSessionId::new(), MessageStatus::Error("x".into()));
        accepted.input_estimate = Some(5_000);
        accepted.account_for_partial_output(&column);
        assert_eq!(accepted.usage, None);
        accepted.status = MessageStatus::Cancelled;
        accepted.account_for_partial_output(&column);
        assert_eq!(accepted.usage.unwrap().input_tokens, 5_000);
        assert!(accepted.cost_usd.unwrap() > 0.0);

        column.content = "Partial".into();
        let reported = TokenUsage {
            input_tokens: 10,
            output_tokens: 99,
            ..TokenUsage::default()
        };
        done.usage = Some(reported);
        done.input_estimate = Some(5_000);
        done.cost_usd = Some(0.5);
        done.account_for_partial_output(&column);
        assert_eq!((done.usage, done.cost_usd), (Some(reported), Some(0.5)));
    }

    #[test]
    fn account_for_partial_output_preserves_provider_billed_cost_over_reply_pricing() {
        let column = ArenaColumn::new(
            ProviderKind::OpenRouter,
            "anthropic/claude-sonnet-4.5",
            ModelParams::default(),
        );
        for reply_pricing in [
            Some(ReplyPricing::Rates(ModelPricing::new(100.0, 200.0))),
            Some(ReplyPricing::Unknown),
        ] {
            let mut done = completion(ArenaSessionId::new(), MessageStatus::Complete);
            done.reply_pricing = reply_pricing;
            done.usage = Some(TokenUsage {
                input_tokens: 1_000_000,
                output_tokens: 1_000_000,
                provider_cost_usd: Some(0.00042),
                ..TokenUsage::default()
            });
            done.account_for_partial_output(&column);
            assert_eq!(done.cost_usd, Some(0.00042));
        }

        // Invalid billed cost falls back cleanly to `reply_pricing` ($300.00).
        let mut fallback = completion(ArenaSessionId::new(), MessageStatus::Complete);
        fallback.reply_pricing = Some(ReplyPricing::Rates(ModelPricing::new(100.0, 200.0)));
        fallback.usage = Some(TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            provider_cost_usd: Some(f64::NAN),
            ..TokenUsage::default()
        });
        fallback.account_for_partial_output(&column);
        assert!((fallback.cost_usd.unwrap() - 300.0).abs() < 1e-9);
    }
}
