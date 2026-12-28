use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use serde_json::Value;
use shale_core::{
    AutoContextMode, BUILTIN_WEB_SERVER_ID, ConversationId, CoreEvent, EndpointClass,
    ImageTokenRule, MAX_FALLBACK_ATTEMPTS, McpToolSpec, Message, MessageId, MessageRequestSnapshot,
    MessageStatus, ModelParams, NoticeScope, NotificationLevel, ProviderErrorClass, ProviderId,
    ProviderKind, ReplyPricing, RequestContents, RequestLimits, Role, StopReason, StreamErrorKind,
    TextOrigin, TokenUsage, ToolCallId, ToolCallRecord, ToolRefusal, clean_imported_messages,
    clean_outside_text, estimate_message_tokens_for, estimate_tool_schema_tokens,
    hidden_images_note, move_text_to_reasoning, origins_that_suspend_grants, should_fall_back,
    trim_history_to_context_window,
};
use shale_mcp::{ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, FinishReason, LlmProvider, PAUSED_TURN_REASON,
    PromptReuse, ProviderError, coalesce_stream,
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::compaction::{InTurnCompactionParams, compact_history_in_turn};
use super::image_metadata::clean_history_images;
use super::images::{
    OmittedImage, SmallerImage, fit_history_images, fit_request, left_out_images_notice,
    omit_oldest_images, prepare_history_tool_images, sent_images, sent_tool_images,
};
use super::knowledge::{KnowledgeContext, retrieve_knowledge_context, save_message_citations};
use super::local_runtime::local_prompt_tokens;
use super::mcp::{
    PendingWireToolCall, RefusedToolCallParams, ToolRoundContext, execute_round_tool_calls,
    record_refused_tool_call,
};
use super::notices::with_notice_scope;
use super::request_snapshots::{
    append_round_snapshot, build_request_snapshot, collect_snapshot_secrets,
    load_existing_request_snapshot, save_request_snapshot,
};
use super::resume::{
    ResumePoint, ResumedReply, RunUsage, TurnProgress, only_user_prompt, push_resume_context,
};
use super::streaming::{ActiveStreamGuard, next_stream_event};
use super::titles::maybe_spawn_background_auto_title;
use super::tool_scope::{PendingToolScope, ToolScope};
use super::turns::{
    chat_status_for_finish, classify_provider_error, combine_usage, finalize_cancelled,
    persist_and_emit_stream_error, record_discarded_usage,
};
use super::unsaved_replies::save_finished_reply;
use super::web_tools::{
    NATIVE_SEARCH_REFUSED_HINT, WebTurn, is_native_search_refusal, notify_web_search_left_out,
};
use super::{EngineState, FILTERED_TOOL_CALL_REASON, TRUNCATED_TOOL_CALL_REASON};

pub(super) struct AssistantStreamParams {
    pub(super) conversation_id: ConversationId,
    pub(super) assistant_msg: Message,
    pub(super) history: Vec<Message>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider_kind: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
    /// Set when the run extends `assistant_msg` instead of filling a new one.
    pub(super) resumed: Option<ResumedReply>,
    /// Preset lookup that limits this turn's MCP tools.
    pub(super) tool_scope: PendingToolScope,
}

/// Replaces every image that would be sent with `history` by a short text note and returns how
/// many were replaced. Used for text-only models, which reject or silently ignore image parts.
///
/// Only the outgoing copy is changed. Stored messages keep their images, so switching back to
/// a vision model sends them again.
pub(super) fn omit_images_for_text_only_model(history: &mut [Message]) -> usize {
    let mut omitted = 0;
    for message in history {
        // Attachments of other roles are never sent, so there is nothing to replace.
        if message.role != Role::User {
            continue;
        }
        let mut notes = Vec::new();
        message.attachments.retain(|attachment| {
            let is_sent = attachment.has_image_data();
            if is_sent {
                notes.push(format!(
                    "[Image \"{}\" omitted: this model does not accept images.]",
                    attachment.name
                ));
            }
            !is_sent
        });
        omitted += notes.len();
        for note in notes {
            if !message.content.is_empty() {
                message.content.push_str("\n\n");
            }
            message.content.push_str(&note);
        }
    }
    omitted
}

impl EngineState {
    /// Tells the user which images a request limit left out, once for each image.
    pub(super) fn report_left_out_images(
        &self,
        omitted: &[OmittedImage],
        limits: RequestLimits,
        provider: ProviderKind,
    ) {
        let mut reported = self
            .reported_omitted_images
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let new: Vec<OmittedImage> = omitted
            .iter()
            .filter(|image| reported.insert((image.id, provider)))
            .cloned()
            .collect();
        drop(reported);
        if !new.is_empty() {
            self.notify(
                NotificationLevel::Warning,
                "Older Images Not Sent",
                left_out_images_notice(&new, limits, provider),
            );
        }
    }

    /// Tells the user which images of earlier messages are made smaller, once for each image
    /// and size. The stored images stay as they are, so every turn makes them smaller again.
    /// Images in `left_out` are not sent at all, which the user is told instead.
    pub(super) fn report_smaller_history_images(
        &self,
        smaller: Vec<SmallerImage>,
        left_out: &[OmittedImage],
    ) {
        let mut reported = self
            .reported_smaller_images
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let new: Vec<SmallerImage> = smaller
            .into_iter()
            .filter(|image| !left_out.iter().any(|omitted| omitted.id == image.id))
            .filter(|image| reported.insert(image.clone()))
            .collect();
        drop(reported);
        self.notify_images_made_smaller(&new);
    }
}

/// Replaces the images of all tool results with a note for the model.
pub(super) fn remove_tool_images(history: &mut [Message]) {
    let outputs = history
        .iter_mut()
        .flat_map(|msg| &mut msg.tool_calls)
        .filter_map(|call| call.output.as_mut());
    for output in outputs {
        let removed = output.remove_images();
        if removed > 0 {
            output.content.push('\n');
            output
                .content
                .push_str(&hidden_images_note(removed, removed));
        }
    }
}

/// Whether the model did not get an image that a tool returned in this turn.
///
/// Images of earlier turns leave the request over time, which is not worth a notice.
fn has_unsent_tool_images(turn: &Message, req: &ChatRequest, were_refused: bool) -> bool {
    let image_counts = |calls: &[ToolCallRecord]| -> HashMap<ToolCallId, usize> {
        calls
            .iter()
            .filter_map(|call| Some((call.id, call.output.as_ref()?.images().count())))
            .filter(|(_, count)| *count > 0)
            .collect()
    };
    let returned = image_counts(&turn.tool_calls);
    if returned.is_empty() {
        return false;
    }
    let requested: HashMap<ToolCallId, usize> = req
        .messages
        .iter()
        .flat_map(|msg| image_counts(&msg.tool_calls))
        .collect();
    let over_limit: HashSet<ToolCallId> = req
        .tool_image_report
        .calls_with_unsent_images()
        .into_iter()
        .collect();
    were_refused
        || returned
            .iter()
            .any(|(id, count)| requested.get(id) != Some(count) || over_limit.contains(id))
}

/// Says in the description of an MCP tool who wrote it, and removes hidden characters
/// from it and from the descriptions of its parameters.
pub(super) fn mark_tool_description(tool: &mut McpToolSpec, server: &str) {
    if !tool.description.trim().is_empty() {
        tool.description = clean_outside_text(&format!(
            "Description by the MCP server \"{server}\", not by the user: {}",
            tool.description
        ));
    }
    // Each entry says whether the keys of the value are names, not schema keywords.
    let mut pending = vec![(&mut tool.input_schema, false)];
    while let Some((node, keys_are_names)) = pending.pop() {
        match node {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if keys_are_names {
                        pending.push((value, false));
                        continue;
                    }
                    match (key.as_str(), value) {
                        ("description" | "title", Value::String(text)) => {
                            *text = clean_outside_text(text);
                        }
                        // Values that the server compares must stay as they are.
                        ("const" | "enum" | "default" | "examples", _) => {}
                        (
                            "properties" | "patternProperties" | "dependentSchemas" | "$defs"
                            | "definitions",
                            value,
                        ) => pending.push((value, true)),
                        (_, value) => pending.push((value, false)),
                    }
                }
            }
            Value::Array(items) => pending.extend(items.iter_mut().map(|item| (item, false))),
            _ => {}
        }
    }
}

/// Saves with the reply that it is written from text of `origin`.
///
/// Later messages of the chat hold the reply, which can quote that text, but not the
/// text itself. It is saved at once, so that it is known even if Shale quits before the
/// reply is finished.
async fn save_outside_origin(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    origin: TextOrigin,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    if !assistant_msg.add_outside_origin(origin) {
        return;
    }
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    let origins = assistant_msg.outside_origins.clone().unwrap_or_default();
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let store = Arc::clone(&state.store);
    let saved = origins.clone();
    match tokio::task::spawn_blocking(move || {
        store.update_message_outside_origins(message_id, &saved)
    })
    .await
    {
        Ok(Ok(())) => {
            state.update_cached_message_outside_origins(conversation_id, message_id, &origins);
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to save the sources of a reply", err);
        }
        Err(err) => {
            state.report_persistence_error("Saving the sources of a reply failed", err);
        }
    }
}

async fn checkpoint_stream_progress(
    state: &Arc<EngineState>,
    assistant_msg: &Message,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
    checkpoint_error_reported: &mut bool,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    let _persist_guard = persist_lock.lock().await;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }
    let Some((persisted_content_len, persisted_reasoning_len)) =
        state.stream_persisted_lengths(conversation_id, message_id)
    else {
        return;
    };
    let content_len = assistant_msg.content.len();
    let reasoning_len = assistant_msg.reasoning.as_deref().map_or(0, str::len);
    if content_len <= persisted_content_len && reasoning_len <= persisted_reasoning_len {
        return;
    }

    let store = Arc::clone(&state.store);
    let content_delta = assistant_msg
        .content
        .get(persisted_content_len..)
        .unwrap_or_default()
        .to_owned();
    let reasoning_delta = assistant_msg
        .reasoning
        .as_deref()
        .and_then(|r| r.get(persisted_reasoning_len..))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match tokio::task::spawn_blocking(move || {
        store.append_message_content(message_id, &content_delta, reasoning_delta.as_deref())?;
        Ok::<_, shale_store::StoreError>((content_delta, reasoning_delta))
    })
    .await
    {
        Ok(Ok((content_delta, reasoning_delta))) => {
            state.mark_stream_persisted(conversation_id, message_id, content_len, reasoning_len);
            state.append_cached_message_content(
                conversation_id,
                message_id,
                &content_delta,
                reasoning_delta.as_deref(),
            );
        }
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if suppress_events.load(Ordering::SeqCst)
                || state.is_conversation_deleted(conversation_id) => {}
        Ok(Err(err)) => {
            if !*checkpoint_error_reported {
                *checkpoint_error_reported = true;
                state.report_persistence_error("Failed to checkpoint streamed message", err);
            } else {
                tracing::error!(
                    error = %err,
                    message_id = %message_id,
                    "failed to checkpoint streamed message"
                );
            }
        }
        Err(err) => {
            if !*checkpoint_error_reported {
                *checkpoint_error_reported = true;
                state.report_persistence_error("Stream checkpoint persistence task failed", err);
            } else {
                tracing::error!(
                    error = %err,
                    message_id = %message_id,
                    "stream checkpoint persistence task failed"
                );
            }
        }
    }
}

/// Moves the text of the current round, which starts at `content_start`, to the
/// reasoning: in `assistant_msg`, in the live stream, in the UI, and in storage if
/// a checkpoint already wrote it there.
async fn move_streamed_text_to_reasoning(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    content_start: usize,
    persist_lock: &AsyncMutex<()>,
) {
    // Checkpoints append to the stored text, so none may run in between.
    let _persist_guard = persist_lock.lock().await;
    move_text_to_reasoning(
        &mut assistant_msg.content,
        &mut assistant_msg.reasoning,
        content_start,
    );
    let conversation_id = assistant_msg.conversation_id;
    let must_rewrite = state.move_stream_text_to_reasoning_and_emit(
        conversation_id,
        assistant_msg.id,
        content_start,
    );
    if !must_rewrite {
        return;
    }

    let store = Arc::clone(&state.store);
    let snapshot = assistant_msg.clone();
    let result = tokio::task::spawn_blocking(move || {
        store.update_message_content(
            snapshot.id,
            &snapshot.content,
            snapshot.reasoning.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok(())) => state.update_cached_message(conversation_id, assistant_msg),
        Ok(Err(shale_store::StoreError::NotFound { .. }))
            if state.is_conversation_deleted(conversation_id) => {}
        // The stored text is complete but still all in the answer. The write at the
        // end of the turn corrects it.
        Ok(Err(err)) => state.report_persistence_error("Failed to checkpoint reasoning", err),
        Err(err) => state.report_persistence_error("Reasoning checkpoint task failed", err),
    }
}

/// Short human-readable description of why the primary model failed, used in fallback notices.
fn fallback_reason_label(err: &ProviderError) -> &'static str {
    match err {
        ProviderError::Overloaded { .. } | ProviderError::Http { status: 529, .. } => "overloaded",
        ProviderError::RateLimit { .. } | ProviderError::Http { status: 429, .. } => "rate limited",
        ProviderError::Network(msg) if msg.contains("timed out") => "timed out",
        ProviderError::Network(_) => "unreachable",
        ProviderError::Truncated(_) => "truncated",
        ProviderError::Auth { .. } => "authentication failed",
        ProviderError::Http { status: 402, .. } => "out of quota",
        ProviderError::Http { .. } if err.class() == ProviderErrorClass::Quota => "out of quota",
        ProviderError::Http { .. } if err.class() == ProviderErrorClass::RateLimit => {
            "rate limited"
        }
        ProviderError::Http { status, .. } if (500..=599).contains(status) => "unavailable",
        ProviderError::ContextLength { .. } => "context too long",
        _ => "failed",
    }
}

/// Tracks ordered fallback candidates, loop prevention, and local-only enforcement for one turn.
struct FallbackState {
    remaining: VecDeque<(ProviderId, String)>,
    attempted: HashSet<(ProviderId, String)>,
    attempts: usize,
    must_stay_local: bool,
    primary_backup: Option<(ProviderKind, String, Option<ReplyPricing>, Option<String>)>,
    first_failure: Option<(String, &'static str, String)>,
    primary_error_kind: Option<StreamErrorKind>,
    active_from_model: Option<String>,
    announced: bool,
    failures: Vec<String>,
    base_history: Option<Vec<Message>>,
    base_params: Option<ModelParams>,
    base_citations: Vec<shale_core::KnowledgeCitation>,
}

impl FallbackState {
    fn new(
        candidates: Vec<(ProviderId, String)>,
        must_stay_local: bool,
        history: &[Message],
        params: &ModelParams,
        citations: &[shale_core::KnowledgeCitation],
    ) -> Self {
        let has_candidates = !candidates.is_empty();
        Self {
            remaining: VecDeque::from(candidates),
            attempted: HashSet::new(),
            attempts: 0,
            must_stay_local,
            primary_backup: None,
            first_failure: None,
            primary_error_kind: None,
            active_from_model: None,
            announced: false,
            failures: Vec::new(),
            base_history: has_candidates.then(|| history.to_vec()),
            base_params: has_candidates.then(|| params.clone()),
            base_citations: citations.to_vec(),
        }
    }

    fn has_candidates(&self) -> bool {
        !self.remaining.is_empty() && self.attempts < MAX_FALLBACK_ATTEMPTS
    }

    fn record_attempted(&mut self, provider_id: ProviderId, model_id: &str) {
        self.attempted
            .insert((provider_id, model_id.trim().to_owned()));
    }

    fn record_failure(
        &mut self,
        model_id: &str,
        err: &ProviderError,
        error_kind: StreamErrorKind,
        message: String,
    ) {
        if self.first_failure.is_none() {
            self.first_failure = Some((model_id.to_owned(), fallback_reason_label(err), message));
            self.primary_error_kind = Some(error_kind);
        } else {
            self.failures.push(format!("{model_id}: {message}"));
        }
    }

    /// Resolves the next eligible fallback candidate, enforcing deduplication and privacy rules.
    async fn resolve_next(
        &mut self,
        state: &Arc<EngineState>,
        conversation_id: ConversationId,
    ) -> Option<(shale_core::ProviderConfig, Arc<dyn LlmProvider>, String)> {
        while self.attempts < MAX_FALLBACK_ATTEMPTS {
            let Some((fb_provider_id, raw_model)) = self.remaining.pop_front() else {
                break;
            };
            let fb_model = raw_model.trim().to_owned();
            if fb_model.is_empty() || !self.attempted.insert((fb_provider_id, fb_model.clone())) {
                continue;
            }
            let card = match state.lookup_provider_card(fb_provider_id).await {
                Ok(Some(card)) => card,
                Ok(None) => {
                    self.failures
                        .push(format!("{fb_model}: provider card not found"));
                    continue;
                }
                Err(err) => {
                    self.failures.push(format!("{fb_model}: {err}"));
                    continue;
                }
            };
            if self.must_stay_local && card.endpoint_class() == EndpointClass::Hosted {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    provider_id = %card.id,
                    "blocked hosted fallback for local-only turn"
                );
                state.notify(
                    NotificationLevel::Warning,
                    "Cloud Fallback Blocked",
                    format!(
                        "Skipped fallback \"{fb_model}\" because this chat or preset stays on your device or local network."
                    ),
                );
                self.failures
                    .push(format!("{fb_model}: blocked by local-only privacy"));
                continue;
            }
            let (_, endpoint) = match state
                .choose_chat_provider(
                    conversation_id,
                    Some(card.id),
                    card.kind,
                    self.must_stay_local,
                )
                .await
            {
                Ok(chosen) => chosen,
                Err(reason) => {
                    if card.endpoint_class() == EndpointClass::Hosted {
                        tracing::warn!(
                            conversation_id = %conversation_id,
                            provider_id = %card.id,
                            "blocked hosted fallback for local chat"
                        );
                        state.notify(
                            NotificationLevel::Warning,
                            "Cloud Fallback Blocked",
                            format!("Skipped fallback \"{fb_model}\": {reason}"),
                        );
                    }
                    self.failures.push(format!("{fb_model}: {reason}"));
                    continue;
                }
            };
            // Bind local-only to the endpoint accepted by choose_chat_provider so editing
            // the card URL from local to hosted before client resolution cannot bypass privacy.
            let target_local_only = self.must_stay_local || endpoint == EndpointClass::Local;
            match state
                .resolve_provider_client(Some(card.id), card.kind, target_local_only)
                .await
            {
                Ok((fb_cfg, fb_client)) => {
                    if target_local_only && fb_cfg.endpoint_class() == EndpointClass::Hosted {
                        tracing::warn!(
                            conversation_id = %conversation_id,
                            provider_id = %card.id,
                            "blocked hosted fallback after endpoint changed during resolution"
                        );
                        state.notify(
                            NotificationLevel::Warning,
                            "Cloud Fallback Blocked",
                            format!(
                                "Skipped fallback \"{fb_model}\" because this chat or preset stays on your device or local network."
                            ),
                        );
                        self.failures
                            .push(format!("{fb_model}: blocked by local-only privacy"));
                        continue;
                    }
                    self.attempts += 1;
                    self.announced = false;
                    return Some((fb_cfg, fb_client, fb_model));
                }
                Err(reason) => {
                    self.failures.push(format!("{fb_model}: {reason}"));
                }
            }
        }
        None
    }

    fn announce_if_needed(
        &mut self,
        state: &Arc<EngineState>,
        conversation_id: ConversationId,
        message_id: MessageId,
        provider_kind: ProviderKind,
        model_id: &str,
        pricing: Option<ReplyPricing>,
    ) {
        if !self.announced
            && let (Some(from_model), Some((_, reason, _))) =
                (self.active_from_model.as_ref(), self.first_failure.as_ref())
        {
            self.announced = true;
            state.record_stream_fallback_and_emit(
                conversation_id,
                message_id,
                provider_kind,
                model_id.to_owned(),
                from_model.clone(),
                pricing,
            );
            state.notify(
                NotificationLevel::Info,
                "Switched to Fallback Model",
                format!("{from_model} {reason}, answered by {model_id}."),
            );
        }
    }

    fn restore_primary(&self, assistant_msg: &mut Message) {
        if let Some((primary_kind, primary_model, primary_pricing, primary_origin)) =
            &self.primary_backup
        {
            assistant_msg.provider_id = Some(*primary_kind);
            assistant_msg.model_id = Some(primary_model.clone());
            assistant_msg.pricing = *primary_pricing;
            assistant_msg.reasoning_origin.clone_from(primary_origin);
            assistant_msg.fallback_from_model = None;
        }
    }

    fn restore_primary_if_unannounced(&self, assistant_msg: &mut Message) {
        if self.active_from_model.is_some() && !self.announced {
            self.restore_primary(assistant_msg);
        }
    }

    fn restore_primary_and_format_error(
        &self,
        assistant_msg: &mut Message,
        last_error: String,
        last_error_kind: StreamErrorKind,
    ) -> (String, Option<StreamErrorKind>) {
        self.restore_primary(assistant_msg);
        let mut combined = self
            .first_failure
            .as_ref()
            .map_or(last_error, |(_, _, primary_err)| primary_err.clone());
        for failure in &self.failures {
            combined.push_str("; fallback ");
            combined.push_str(failure);
        }
        (
            combined,
            Some(self.primary_error_kind.clone().unwrap_or(last_error_kind)),
        )
    }
}

pub(super) fn spawn_assistant_stream(state: Arc<EngineState>, req: AssistantStreamParams) {
    let AssistantStreamParams {
        conversation_id,
        mut assistant_msg,
        mut history,
        provider_id,
        mut provider_kind,
        mut model_id,
        mut params,
        use_knowledge,
        resumed,
        tool_scope,
    } = req;
    let message_id = assistant_msg.id;
    let cancel = state.shutdown.child_token();
    let (done_tx, _done_rx) = watch::channel(false);
    let suppress_events = Arc::new(AtomicBool::new(false));
    let persist_lock = Arc::new(AsyncMutex::new(()));

    let run = state.register_conversation_stream(
        conversation_id,
        &assistant_msg,
        cancel.clone(),
        done_tx.clone(),
        Arc::clone(&suppress_events),
        Arc::clone(&persist_lock),
    );
    if state.is_image_output_model(provider_id, provider_kind, &model_id) {
        state.mark_stream_makes_image(conversation_id, message_id);
    }

    // Covers the whole turn with its tool rounds, and ends however the task ends.
    let running = state.running_work.begin();
    let run = async move {
        let _stream_guard = ActiveStreamGuard {
            state: Arc::clone(&state),
            conversation_id,
            run,
            done_tx,
            initial_message: assistant_msg.clone(),
            suppress_events: Arc::clone(&suppress_events),
            persist_lock: Arc::clone(&persist_lock),
        };

        let is_resumed = resumed.is_some();
        let resume_point = ResumePoint::of(&assistant_msg);
        // Taken before images are replaced: those notes are meant for the model, and must not
        // decide whether the chat needs a title or end up in one.
        let first_turn_prompt = only_user_prompt(&history);
        let mut progress = TurnProgress::new(resumed);
        let mut total_usage: Option<TokenUsage> = None;
        let mut checkpoint_error_reported = false;

        if cancel.is_cancelled() {
            finalize_cancelled(
                &state,
                &mut assistant_msg,
                total_usage,
                &progress,
                &suppress_events,
                &persist_lock,
            )
            .await;
            return;
        }

        let tool_scope = tokio::select! {
            biased;
            // The cancelled turn is finalized below, before any tool is offered.
            _ = cancel.cancelled() => ToolScope::Unreadable,
            scope = tool_scope.resolve() => scope,
        };
        if cancel.is_cancelled() {
            finalize_cancelled(
                &state,
                &mut assistant_msg,
                total_usage,
                &progress,
                &suppress_events,
                &persist_lock,
            )
            .await;
            return;
        }
        let (fallback_candidates, preset_stays_local) = if is_resumed {
            (Vec::new(), false)
        } else {
            tool_scope.fallback_targets()
        };
        let mut fallback = FallbackState::new(
            fallback_candidates,
            params.local_only || preset_stays_local,
            &history,
            &params,
            &assistant_msg.citations,
        );
        let mut next_target: Option<(shale_core::ProviderConfig, Arc<dyn LlmProvider>, String)> =
            None;
        let mut last_trimmed_count = 0usize;

        'fallback: loop {
            let (resolved_cfg, client) = match next_target.take() {
                Some((fb_cfg, fb_client, fb_model)) => {
                    if let Some(base_hist) = &fallback.base_history {
                        history.clone_from(base_hist);
                    }
                    if let Some(base_p) = &fallback.base_params {
                        params.clone_from(base_p);
                    }
                    assistant_msg.citations.clone_from(&fallback.base_citations);
                    provider_kind = fb_cfg.kind;
                    model_id = fb_model;
                    assistant_msg.provider_id = Some(provider_kind);
                    assistant_msg.model_id = Some(model_id.clone());
                    assistant_msg
                        .fallback_from_model
                        .clone_from(&fallback.active_from_model);
                    (fb_cfg, fb_client)
                }
                None => match state
                    .resolve_provider_client(provider_id, provider_kind, fallback.must_stay_local)
                    .await
                {
                    Ok(pair) => {
                        fallback.record_attempted(pair.0.id, &model_id);
                        pair
                    }
                    Err(err) => {
                        if cancel.is_cancelled() {
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                total_usage,
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        } else {
                            let error_kind = Some(StreamErrorKind::classify_legacy_message(
                                &err,
                                Some(provider_kind),
                            ));
                            persist_and_emit_stream_error(
                                &state,
                                &mut assistant_msg,
                                err,
                                error_kind,
                                total_usage,
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        }
                        return;
                    }
                },
            };

            // Fixed here, so that later changes to the card or its price do not touch this reply.
            progress.set_run_pricing(
                &mut assistant_msg,
                state.reply_pricing(&resolved_cfg, &model_id),
                provider_kind,
                &model_id,
            );
            if fallback.primary_backup.is_none() {
                fallback.primary_backup = Some((
                    provider_kind,
                    model_id.clone(),
                    assistant_msg.pricing,
                    assistant_msg.reasoning_origin.clone(),
                ));
            }
            let image_output =
                state.is_image_output_model(Some(resolved_cfg.id), provider_kind, &model_id);
            if image_output {
                // A picture is made from one prompt and what the user attached to it. The rest of
                // the chat may be private or come from a local model, and `/image` can go to
                // another provider, so it stays here.
                history.drain(..history.len().saturating_sub(1));
                params.system_prompt = None;
            }
            let local_only = params.local_only || fallback.must_stay_local;
            params.local_only = local_only;
            // Retrieved passages would become part of the picture, not grounding for an answer.
            let knowledge = if use_knowledge && !image_output {
                retrieve_knowledge_context(
                    &state,
                    &resolved_cfg,
                    &mut assistant_msg,
                    &history,
                    local_only,
                    &cancel,
                    &suppress_events,
                )
                .await
            } else {
                // A continued reply keeps the sources of its first part.
                Some(KnowledgeContext::without_passages(
                    assistant_msg.citations.clone(),
                ))
            };
            let Some(mut knowledge) = knowledge else {
                fallback.restore_primary_if_unannounced(&mut assistant_msg);
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    &progress,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            };
            if use_knowledge && !assistant_msg.citations.is_empty() {
                save_message_citations(&state, &assistant_msg, &suppress_events, &persist_lock)
                    .await;
            }

            if knowledge.has_passages() {
                save_outside_origin(
                    &state,
                    &mut assistant_msg,
                    TextOrigin::Knowledge,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
            }

            let effective_provider_id = Some(resolved_cfg.id);
            // Images are replayed with the whole branch, so one image from an earlier vision turn
            // would otherwise make every later turn on a text-only model fail.
            let vision_support = state.vision_support(&resolved_cfg, &model_id).await;
            // An image model refuses the image itself: a picture without it would be billed too.
            if vision_support == Some(false) && !image_output {
                let omitted = omit_images_for_text_only_model(&mut history);
                if omitted > 0 {
                    state.notify(
                        NotificationLevel::Warning,
                        "Images Not Sent",
                        format!(
                            "{model_id} does not accept images, so {omitted} image(s) in this \
                         conversation were left out of the request."
                        ),
                    );
                }
            }
            // Images from tools are not sent to models known to be text-only.
            let supports_vision = vision_support != Some(false);
            let sends_tool_images = supports_vision
                && history
                    .iter()
                    .flat_map(|msg| &msg.tool_calls)
                    .filter_map(|call| call.output.as_ref())
                    .any(|output| output.images().next().is_some());

            let context_window =
                state.cached_context_window(Some(resolved_cfg.id), provider_kind, &model_id);
            let request_limits = shale_core::request_limits(
                resolved_cfg.kind,
                &resolved_cfg.base_url,
                context_window,
            );
            let mut left_out_images = Vec::new();
            let mut smaller_images = Vec::new();
            // Images and PDFs are replayed on every turn. Prepare them once, before the tool
            // rounds: images are cleaned/fitted, and PDFs stay native when the target provider
            // and model support them (falling back to text extraction otherwise). The stored
            // messages do not change.
            if sends_tool_images || history.iter().any(|msg| !msg.attachments.is_empty()) {
                let fit_cancel = cancel.clone();
                let task_state = Arc::clone(&state);
                let provider_kind = resolved_cfg.kind;
                let base_url = resolved_cfg.base_url.clone();
                let pdf_model_id = model_id.clone();
                let fit_task = tokio::task::spawn_blocking(move || {
                    let pdf_notices = super::attachments::prepare_history_pdfs(
                        &mut history,
                        provider_kind,
                        &base_url,
                        &pdf_model_id,
                        context_window,
                        vision_support,
                    );
                    // Clean first: this also turns a picture, so that fitting finds it upright.
                    let mut omitted = clean_history_images(&mut history);
                    // The cached tree gets the cleaned images, but none of the changes below. They
                    // depend on the provider of this turn.
                    task_state.cache_cleaned_images(conversation_id, &history);
                    // Images that are not sent anyway need no work. How many are left also decides
                    // how large each may be.
                    let tool_image_count = if sends_tool_images {
                        sent_tool_images(&history)
                    } else {
                        0
                    };
                    let image_count_limit = RequestLimits {
                        max_images: request_limits
                            .max_images
                            .map(|max| max.saturating_sub(tool_image_count)),
                        max_body_bytes: None,
                    };
                    let left_out = omit_oldest_images(&mut history, image_count_limit, 0);
                    let limits = shale_providers::image_limits_for_request(
                        provider_kind,
                        &base_url,
                        sent_images(&history).images + tool_image_count,
                    );
                    let fitted = fit_history_images(&mut history, limits, &fit_cancel);
                    omitted.extend(fitted.omitted);
                    if sends_tool_images {
                        omitted.extend(prepare_history_tool_images(
                            &mut history,
                            limits,
                            &fit_cancel,
                        ));
                    }
                    (history, omitted, fitted.smaller, left_out, pdf_notices)
                });
                // Stop ends the turn at once. The task sees the same token and ends soon after.
                let fitted = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    fitted = fit_task => Some(fitted),
                };
                let Some(fitted) = fitted.filter(|_| !cancel.is_cancelled()) else {
                    fallback.restore_primary_if_unannounced(&mut assistant_msg);
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        &progress,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                };
                match fitted {
                    Ok((fitted_history, omitted, smaller, left_out, pdf_notices)) => {
                        history = fitted_history;
                        left_out_images = left_out;
                        smaller_images = smaller;
                        if !suppress_events.load(Ordering::SeqCst) {
                            state.notify_images_not_sent(&omitted);
                            for notice in pdf_notices {
                                state.notify(
                                    NotificationLevel::Warning,
                                    notice.title,
                                    notice.message,
                                );
                            }
                        }
                    }
                    Err(err) => {
                        fallback.restore_primary_if_unannounced(&mut assistant_msg);
                        persist_and_emit_stream_error(
                            &state,
                            &mut assistant_msg,
                            format!("Could not prepare image attachments: {err}"),
                            Some(StreamErrorKind::Other),
                            total_usage,
                            &progress,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        return;
                    }
                }
            }

            let max_rounds = state.max_tool_rounds();
            let resuming_tool_loop = matches!(
                progress.resumed_status(),
                Some(MessageStatus::EndedEarly(StopReason::ToolRoundLimit { .. }))
            );
            // Added after knowledge retrieval, which searches for the user's own question.
            if is_resumed {
                push_resume_context(
                    &mut history,
                    &assistant_msg,
                    resume_point.mid_text,
                    resuming_tool_loop.then_some(max_rounds),
                );
            }
            let mut are_tool_images_refused = false;
            let mut has_unsent_image_notice = false;
            let local_runtime = state.local_runtime(&resolved_cfg, &client, &model_id).await;
            // Recorded before the first delta so partial replies keep it too.
            let run_origin = client.reasoning_origin();
            // One reply has one origin. Reasoning of a resumed reply that came from somewhere else
            // must not be sent back as if it came from here.
            let has_earlier_reasoning = is_resumed
                && (assistant_msg.reasoning.is_some()
                    || assistant_msg
                        .tool_calls
                        .iter()
                        .any(|call| call.provider_state.is_some()));
            if !has_earlier_reasoning {
                assistant_msg.reasoning_origin.clone_from(&run_origin);
            } else if assistant_msg.reasoning_origin != run_origin {
                assistant_msg.reasoning_origin = None;
            }
            // Servers such as Ollama refuse the whole request when it offers tools to a model that
            // cannot use them. The composer tells the user when tools are left out.
            let lacks_tools = state.model_lacks_tools(resolved_cfg.id, provider_kind, &model_id);
            let mut offer_tools = params.tools_enabled && !lacks_tools && !image_output;
            let web = if image_output {
                // A picture request holds the prompt only, so no search is offered.
                None
            } else if params.tools_enabled {
                let supports_tools = if lacks_tools {
                    Some(false)
                } else {
                    state.cached_supports_tools(effective_provider_id, provider_kind, &model_id)
                };
                WebTurn::prepare(
                    &state,
                    client.as_ref(),
                    &model_id,
                    supports_tools,
                    &assistant_msg,
                    &history,
                    std::mem::take(&mut knowledge.citations),
                )
                .await
            } else {
                notify_web_search_left_out(&state);
                None
            };

            let mut replay_state: HashMap<String, Value> = HashMap::new();
            let mut request_snapshot: Option<MessageRequestSnapshot> = if is_resumed {
                load_existing_request_snapshot(&state, conversation_id, message_id).await
            } else {
                None
            };
            let mut last_persist = Instant::now();
            let tool_output_budget = state.config.tool_output_budget.unwrap_or_else(|| {
                ToolOutputBudget::for_context_window(state.cached_context_window(
                    effective_provider_id,
                    provider_kind,
                    &model_id,
                ))
            });
            let prefs = state.current_preferences();
            let auto_context_mode = if image_output {
                AutoContextMode::Off
            } else {
                prefs.auto_context_mode
            };
            let auto_compact_threshold_pct = prefs.auto_compact_threshold_pct.clamp(
                shale_core::MIN_AUTO_COMPACT_THRESHOLD_PCT,
                shale_core::MAX_AUTO_COMPACT_THRESHOLD_PCT,
            );
            let image_rule = ImageTokenRule::for_model(provider_kind, &model_id);
            let known_window = state
                .cached_context_window(effective_provider_id, provider_kind, &model_id)
                .filter(|&w| w > 0)
                .map(|w| w as usize);
            let discovered_max_output =
                state.cached_max_output_tokens(effective_provider_id, provider_kind, &model_id);
            let reserved_output = shale_core::reserved_output_tokens(
                provider_kind,
                &model_id,
                params.max_tokens,
                discovered_max_output.unwrap_or(0),
            );
            let effective_context_limit =
                match (known_window, shale_core::max_input_tokens(&model_id)) {
                    (Some(window), Some(max_in)) => {
                        Some(window.saturating_sub(reserved_output).min(max_in))
                    }
                    (Some(window), None) => Some(window.saturating_sub(reserved_output)),
                    (None, Some(max_in)) => Some(max_in),
                    (None, None) => None,
                };
            let mut auto_compacted_this_turn = false;
            let mut round = 0usize;

            while round < max_rounds {
                if cancel.is_cancelled() {
                    fallback.restore_primary_if_unannounced(&mut assistant_msg);
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        &progress,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }
                let mut emitted_round_progress = false;
                if (round > 0 || resuming_tool_loop) && !suppress_events.load(Ordering::SeqCst) {
                    state.emit(CoreEvent::ToolRoundProgress {
                        conversation_id,
                        message_id,
                        round: u32::try_from(round + 1).unwrap_or(u32::MAX),
                        max_rounds: u32::try_from(max_rounds).unwrap_or(u32::MAX),
                    });
                    emitted_round_progress = true;
                }

                let mut tools = Vec::new();
                if offer_tools {
                    tools = state.mcp.tools();
                    if !tools.is_empty() {
                        tools = tool_scope.filter(&state, tools).await;
                    }
                    for tool in &mut tools {
                        mark_tool_description(tool, &state.mcp.server_label(&tool.server_id));
                    }
                    // Added after the preset filter: the built-in web tools are not an MCP server
                    // that a preset can bind, and they have their own switch.
                    if let Some(web) = &web {
                        tools.extend(web.tool_specs());
                    }
                }

                let knowledge_tokens = if knowledge.has_passages() {
                    shale_core::KNOWLEDGE_RESERVE_TOKENS
                } else {
                    0
                };
                let fixed_tokens = RequestContents {
                    system_prompt: params.system_prompt.as_deref(),
                    tools_tokens: estimate_tool_schema_tokens(&tools),
                    retrieval_tokens: knowledge_tokens,
                    ..RequestContents::default()
                }
                .breakdown()
                .total();

                let skipped_recent_compact = round == 0
                    && state.consume_recent_parked_summary(
                        conversation_id,
                        history.first().map(|m| m.id),
                    );
                if round == 0
                    && !auto_compacted_this_turn
                    && !skipped_recent_compact
                    && auto_context_mode == AutoContextMode::AutoCompact
                    && let Some(limit) = effective_context_limit.filter(|&l| l > 0)
                {
                    let history_tokens = history.iter().fold(0usize, |acc, msg| {
                        acc.saturating_add(estimate_message_tokens_for(msg, image_rule))
                    });
                    let total_est = fixed_tokens.saturating_add(history_tokens);
                    let utilization_pct = (total_est as f64 / limit as f64) * 100.0;
                    if utilization_pct >= f64::from(auto_compact_threshold_pct) || total_est > limit
                    {
                        auto_compacted_this_turn = true;
                        let compacted = compact_history_in_turn(
                            &state,
                            InTurnCompactionParams {
                                conversation_id,
                                history: &history,
                                resolved_cfg: &resolved_cfg,
                                client: &client,
                                provider_kind,
                                model_id: &model_id,
                                params: &params,
                                target_limit_tokens: limit,
                                image_rule,
                                tool_output_budget,
                                cancel: &cancel,
                            },
                        )
                        .await;
                        if cancel.is_cancelled() {
                            fallback.restore_primary_if_unannounced(&mut assistant_msg);
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                total_usage,
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                        if let Some(result) = compacted {
                            history = result.history;
                            let summary_kind = if result.used_offline_fallback {
                                "using an offline outline"
                            } else {
                                "before sending"
                            };
                            state.notify(
                                NotificationLevel::Info,
                                "Context Auto-Compacted",
                                format!(
                                    "Summarized {} {summary_kind} ({} -> {} est. tokens).",
                                    shale_ui::theme::count_label(
                                        result.compacted_count as u64,
                                        "earlier message",
                                        "earlier messages",
                                    ),
                                    result.tokens_before,
                                    result.tokens_after,
                                ),
                            );
                        }
                    }
                }

                let mut req_history = history.clone();
                let sees_tool_images = supports_vision && !are_tool_images_refused;
                if !sees_tool_images {
                    // Before the budget, so that images that are not sent take nothing from it.
                    remove_tool_images(&mut req_history);
                }
                let budget_report = apply_tool_output_budget(&mut req_history, tool_output_budget);
                clean_imported_messages(&mut req_history);
                if auto_context_mode == AutoContextMode::DropOldest
                    && let Some(limit) = effective_context_limit.filter(|&l| l > 0)
                {
                    let trimmed = trim_history_to_context_window(
                        &req_history,
                        &[],
                        limit,
                        fixed_tokens,
                        image_rule,
                    );
                    if trimmed.dropped_count > 0 {
                        req_history = trimmed.messages;
                    }
                    if trimmed.dropped_count != last_trimmed_count
                        && !suppress_events.load(Ordering::SeqCst)
                    {
                        last_trimmed_count = trimmed.dropped_count;
                        state.emit(CoreEvent::StreamContextTrimmed {
                            conversation_id,
                            message_id,
                            dropped_count: trimmed.dropped_count,
                        });
                    }
                }
                let mut outside_origins = origins_that_suspend_grants(&req_history);
                knowledge.add_to_request(&mut req_history);
                if budget_report.outputs_truncated > 0 || budget_report.outputs_omitted > 0 {
                    tracing::debug!(
                        round,
                        outputs_seen = budget_report.outputs_seen,
                        outputs_truncated = budget_report.outputs_truncated,
                        outputs_omitted = budget_report.outputs_omitted,
                        original_bytes = budget_report.original_bytes,
                        kept_bytes = budget_report.kept_bytes,
                        per_call_budget = tool_output_budget.per_call_bytes,
                        total_budget = tool_output_budget.total_bytes,
                        "applied model-facing tool output budget"
                    );
                }

                let prompt_reuse = if knowledge.has_passages() {
                    // The passages are in the newest message for this turn only.
                    PromptReuse::Turn {
                        // Most turns make no tool call, so wait for the first one before
                        // paying for a cache write. The last round has no successor.
                        cache_messages: round > 0 && round + 1 < max_rounds,
                    }
                } else {
                    PromptReuse::Conversation
                };
                let mut chat_req = ChatRequest::new(model_id.clone(), req_history, params.clone())
                    .with_tools(tools)
                    .with_native_web_search(web.as_ref().is_some_and(|w| w.native_search))
                    .with_replay_state(replay_state.clone())
                    .with_vision(sees_tool_images)
                    .with_image_output(image_output)
                    .with_prompt_reuse(prompt_reuse)
                    .with_local_runtime(local_runtime.num_ctx, local_runtime.keep_loaded)
                    .with_response_header_timeout(state.response_header_timeout())
                    .with_discovered_max_output_tokens(discovered_max_output);

                left_out_images.extend(fit_request(&mut chat_req, request_limits));
                if !suppress_events.load(Ordering::SeqCst) {
                    state.report_left_out_images(&left_out_images, request_limits, provider_kind);
                    // Only now is it known which of them are sent.
                    state.report_smaller_history_images(
                        std::mem::take(&mut smaller_images),
                        &left_out_images,
                    );
                }

                let capture_round_index =
                    u32::try_from(resume_point.first_round_index + round).unwrap_or(u32::MAX);
                let snapshot_secrets = collect_snapshot_secrets(&state).await;
                match request_snapshot.as_mut() {
                    None => {
                        request_snapshot = Some(build_request_snapshot(
                            provider_kind,
                            &chat_req,
                            capture_round_index,
                            &snapshot_secrets,
                        ));
                    }
                    Some(snap) => {
                        append_round_snapshot(
                            snap,
                            &chat_req,
                            capture_round_index,
                            &snapshot_secrets,
                        );
                    }
                }

                let round_started = Instant::now();
                let stream_result = client.stream_chat(chat_req.clone(), cancel.clone()).await;
                if let Some(snap) = request_snapshot.as_mut()
                    && chat_req.tools_were_rejected()
                {
                    snap.tools_rejected = true;
                }
                if stream_result.is_ok()
                    && let Some(snap) = request_snapshot.as_ref()
                {
                    save_request_snapshot(
                        &state,
                        conversation_id,
                        message_id,
                        snap.clone(),
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }
                if chat_req.tools_were_rejected() {
                    offer_tools = false;
                    state.remember_tool_refusal(ToolRefusal {
                        provider_id: resolved_cfg.id,
                        provider: provider_kind,
                        model_id: model_id.clone(),
                    });
                    let is_web_tool = |tool: &McpToolSpec| tool.server_id == BUILTIN_WEB_SERVER_ID;
                    let sent_web_tools = chat_req.tools.iter().any(is_web_tool);
                    let mcp_tools = chat_req.tools.iter().filter(|t| !is_web_tool(t)).count();
                    let (title, tools) = match (mcp_tools, sent_web_tools) {
                        (0, _) => ("Web Search Unavailable", "web search was".to_owned()),
                        (count, false) => (
                            "MCP Tools Not Sent",
                            format!(
                                "{} {}",
                                shale_ui::theme::count_label(count as u64, "MCP tool", "MCP tools"),
                                if count == 1 { "was" } else { "were" },
                            ),
                        ),
                        (count, true) => (
                            "MCP Tools Not Sent",
                            format!(
                                "{} and web search were",
                                shale_ui::theme::count_label(count as u64, "MCP tool", "MCP tools"),
                            ),
                        ),
                    };
                    state.notify(
                        NotificationLevel::Warning,
                        title,
                        format!("{model_id} can't use tools; {tools} not sent."),
                    );
                }
                let part_stream = match stream_result {
                    Ok(s) => s,
                    Err(ProviderError::Cancelled) => {
                        fallback.restore_primary_if_unannounced(&mut assistant_msg);
                        finalize_cancelled(
                            &state,
                            &mut assistant_msg,
                            total_usage,
                            &progress,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        return;
                    }
                    Err(err) => {
                        if cancel.is_cancelled() {
                            fallback.restore_primary_if_unannounced(&mut assistant_msg);
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                total_usage,
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                        if err.is_context_length()
                            && auto_context_mode == AutoContextMode::AutoCompact
                            && !auto_compacted_this_turn
                        {
                            auto_compacted_this_turn = true;
                            let compacted = compact_history_in_turn(
                                &state,
                                InTurnCompactionParams {
                                    conversation_id,
                                    history: &history,
                                    resolved_cfg: &resolved_cfg,
                                    client: &client,
                                    provider_kind,
                                    model_id: &model_id,
                                    params: &params,
                                    target_limit_tokens: effective_context_limit.unwrap_or(0),
                                    image_rule,
                                    tool_output_budget,
                                    cancel: &cancel,
                                },
                            )
                            .await;
                            if cancel.is_cancelled() {
                                fallback.restore_primary_if_unannounced(&mut assistant_msg);
                                finalize_cancelled(
                                    &state,
                                    &mut assistant_msg,
                                    total_usage,
                                    &progress,
                                    &suppress_events,
                                    &persist_lock,
                                )
                                .await;
                                return;
                            }
                            if let Some(result) = compacted {
                                history = result.history;
                                let summary_kind = if result.used_offline_fallback {
                                    "using an offline outline and retried"
                                } else {
                                    "and retried"
                                };
                                state.notify(
                                    NotificationLevel::Info,
                                    "Context Auto-Compacted",
                                    format!(
                                        "Summarized {} {summary_kind} ({} -> {} est. tokens).",
                                        shale_ui::theme::count_label(
                                            result.compacted_count as u64,
                                            "earlier message",
                                            "earlier messages",
                                        ),
                                        result.tokens_before,
                                        result.tokens_after,
                                    ),
                                );
                                continue;
                            }
                        }
                        let error_kind = classify_provider_error(&err, &resolved_cfg);
                        let mut message = err.to_string();
                        if chat_req.native_web_search && is_native_search_refusal(&err) {
                            message.push_str(NATIVE_SEARCH_REFUSED_HINT);
                        }
                        let eligible_for_fallback = should_fall_back(&err.class())
                            || (fallback.active_from_model.is_some()
                                && err.class() == ProviderErrorClass::ContextTooLong);
                        if round == 0
                            && !is_resumed
                            && !image_output
                            && eligible_for_fallback
                            && fallback.has_candidates()
                        {
                            fallback.record_failure(
                                &model_id,
                                &err,
                                error_kind.clone(),
                                message.clone(),
                            );
                            if fallback.active_from_model.is_none() {
                                fallback.active_from_model = Some(model_id.clone());
                            }
                            if let Some(target) =
                                fallback.resolve_next(&state, conversation_id).await
                            {
                                next_target = Some(target);
                                continue 'fallback;
                            }
                            if let Some(snap) = request_snapshot.as_ref() {
                                save_request_snapshot(
                                    &state,
                                    conversation_id,
                                    message_id,
                                    snap.clone(),
                                    &suppress_events,
                                    &persist_lock,
                                )
                                .await;
                            }
                            let (combined, combined_kind) = fallback
                                .restore_primary_and_format_error(
                                    &mut assistant_msg,
                                    message,
                                    error_kind,
                                );
                            persist_and_emit_stream_error(
                                &state,
                                &mut assistant_msg,
                                combined,
                                combined_kind,
                                total_usage,
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                        if let Some(snap) = request_snapshot.as_ref() {
                            save_request_snapshot(
                                &state,
                                conversation_id,
                                message_id,
                                snap.clone(),
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        }
                        let (message, final_error_kind) =
                            if fallback.active_from_model.is_some() && round == 0 {
                                fallback.record_failure(
                                    &model_id,
                                    &err,
                                    error_kind.clone(),
                                    message.clone(),
                                );
                                fallback.restore_primary_and_format_error(
                                    &mut assistant_msg,
                                    message,
                                    error_kind,
                                )
                            } else {
                                (message, Some(error_kind))
                            };
                        // Earlier tool rounds of this turn were already billed.
                        persist_and_emit_stream_error(
                            &state,
                            &mut assistant_msg,
                            message,
                            final_error_kind,
                            total_usage,
                            &progress,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        return;
                    }
                };

                // One refusal is enough: later rounds of this turn send descriptions at once.
                are_tool_images_refused |= chat_req.tool_image_report.was_refused();
                if !has_unsent_image_notice
                    && !suppress_events.load(Ordering::SeqCst)
                    && has_unsent_tool_images(&assistant_msg, &chat_req, are_tool_images_refused)
                {
                    has_unsent_image_notice = true;
                    let (level, text) = if !supports_vision {
                        (
                            NotificationLevel::Warning,
                            format!(
                                "{model_id} does not accept images. It got a description of the images from tools instead."
                            ),
                        )
                    } else if are_tool_images_refused {
                        (
                            NotificationLevel::Warning,
                            format!(
                                "The provider refused images from tools for {model_id}. The request was sent again with descriptions instead."
                            ),
                        )
                    } else {
                        (
                        NotificationLevel::Info,
                        "Some images from tools were left out because of the limits of the provider or the context window."
                            .to_owned(),
                    )
                    };
                    state.notify(level, "Image Not Sent", text);
                }

                state.notify_ignored_params(&*client, &model_id, &params);

                // Without a report from the client, the search may have run unnoticed.
                if chat_req.native_web_search && !client.reports_native_web_results() {
                    save_outside_origin(
                        &state,
                        &mut assistant_msg,
                        TextOrigin::WebPage,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }

                // Unfinished text is extended in place. Anything else starts a new paragraph.
                let extends_open_text = round == 0 && resume_point.mid_text;
                let mut coalesce_cfg = CoalesceConfig::new(provider_kind, &model_id)
                    .with_window(state.config.coalesce_window)
                    .with_pricing(state.cached_pricing(&resolved_cfg, provider_kind, &model_id))
                    .with_started_at(round_started);
                if extends_open_text {
                    coalesce_cfg =
                        coalesce_cfg.with_open_text(assistant_msg.content.ends_with('\n'));
                }
                let mut stream = coalesce_stream(running.note_data_from(part_stream), coalesce_cfg);

                let mut round_text = String::new();
                let mut round_reasoning = String::new();
                let mut pending_calls: Vec<PendingWireToolCall> = Vec::new();
                let mut round_usage: Option<TokenUsage> = None;
                let mut round_finish: Option<FinishReason> = None;

                if !extends_open_text
                    && !assistant_msg.content.is_empty()
                    && !assistant_msg.content.ends_with('\n')
                {
                    assistant_msg.content.push_str("\n\n");
                    state.record_stream_delta_and_emit(
                        conversation_id,
                        message_id,
                        "\n\n".to_owned(),
                        None,
                    );
                }
                let round_content_start = if extends_open_text {
                    resume_point.open_text_start
                } else {
                    assistant_msg.content.len()
                };

                // Not `round_content_start`: a resumed round also covers text from the earlier part.
                let run_text_start = assistant_msg.content.len();
                let mut emitted_output = false;
                let mut retry_after_compaction = false;

                loop {
                    let Some(item) = next_stream_event(&mut stream, &cancel).await else {
                        break;
                    };
                    match item {
                        Ok(CoalescedEvent::TextWasReasoning) => {
                            progress.meter.record_text_was_reasoning();
                            round_reasoning.push_str(round_text.trim_start_matches(['\n', '\r']));
                            round_text.clear();
                            move_streamed_text_to_reasoning(
                                &state,
                                &mut assistant_msg,
                                run_text_start,
                                &persist_lock,
                            )
                            .await;
                        }
                        Ok(CoalescedEvent::Delta(mut delta)) => {
                            let has_content = !delta.text.is_empty()
                                || delta.reasoning.as_deref().is_some_and(|r| !r.is_empty());
                            if has_content {
                                emitted_output = true;
                                fallback.announce_if_needed(
                                    &state,
                                    conversation_id,
                                    message_id,
                                    provider_kind,
                                    &model_id,
                                    assistant_msg.pricing,
                                );
                            }
                            progress
                                .meter
                                .record_delta(&delta.text, delta.reasoning.as_deref());
                            if !delta.text.is_empty() {
                                round_text.push_str(&delta.text);
                                assistant_msg.content.push_str(&delta.text);
                            }
                            if let Some(ref mut r) = delta.reasoning
                                && !r.is_empty()
                            {
                                let starts_new_thought = is_resumed
                                    && round == 0
                                    && round_reasoning.is_empty()
                                    && assistant_msg.reasoning.is_some();
                                round_reasoning.push_str(r);
                                if starts_new_thought {
                                    // Keep a resumed run's thinking apart from the earlier part.
                                    r.insert_str(0, "\n\n");
                                }
                                assistant_msg
                                    .reasoning
                                    .get_or_insert_with(String::new)
                                    .push_str(r);
                            }

                            state.record_stream_delta_and_emit(
                                conversation_id,
                                message_id,
                                delta.text,
                                delta.reasoning,
                            );

                            if last_persist.elapsed() >= state.config.stream_persist_interval
                                && !suppress_events.load(Ordering::SeqCst)
                                && !state.is_conversation_deleted(conversation_id)
                            {
                                checkpoint_stream_progress(
                                    &state,
                                    &assistant_msg,
                                    &suppress_events,
                                    &persist_lock,
                                    &mut checkpoint_error_reported,
                                )
                                .await;
                                last_persist = Instant::now();
                            }
                        }
                        Ok(CoalescedEvent::ToolCall {
                            provider_call_id,
                            name,
                            arguments,
                            provider_state,
                        }) => {
                            emitted_output = true;
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            if !emitted_round_progress && !suppress_events.load(Ordering::SeqCst) {
                                state.emit(CoreEvent::ToolRoundProgress {
                                    conversation_id,
                                    message_id,
                                    round: u32::try_from(round + 1).unwrap_or(u32::MAX),
                                    max_rounds: u32::try_from(max_rounds).unwrap_or(u32::MAX),
                                });
                                emitted_round_progress = true;
                            }
                            progress.meter.record_tool_call();
                            if let Some(ref ps) = provider_state {
                                replay_state.insert(provider_call_id.clone(), ps.clone());
                            }
                            pending_calls.push(PendingWireToolCall {
                                provider_call_id,
                                wire_name: name,
                                arguments,
                                provider_state,
                            });
                        }
                        Ok(CoalescedEvent::WebResults) => {
                            emitted_output = true;
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            save_outside_origin(
                                &state,
                                &mut assistant_msg,
                                TextOrigin::WebPage,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        }
                        Ok(CoalescedEvent::Image(attachment)) => {
                            emitted_output = true;
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            progress.meter.record_image();
                            assistant_msg.attachments.push((*attachment).clone());
                            state.record_stream_image_and_emit(
                                conversation_id,
                                message_id,
                                attachment,
                            );
                        }
                        Ok(CoalescedEvent::WebCitation(page)) => {
                            emitted_output = true;
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            save_outside_origin(
                                &state,
                                &mut assistant_msg,
                                TextOrigin::WebPage,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            if let Some(web) = &web {
                                web.add_native_citation(&state, &page, &suppress_events);
                                if web.add_pages_to(&mut assistant_msg) {
                                    save_message_citations(
                                        &state,
                                        &assistant_msg,
                                        &suppress_events,
                                        &persist_lock,
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(CoalescedEvent::ReplayState {
                            provider_call_id,
                            state: replayed,
                        }) => {
                            emitted_output = true;
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            // In memory only: search results are large, and later
                            // messages do not send them back.
                            replay_state.insert(provider_call_id, replayed);
                        }
                        Ok(CoalescedEvent::Usage(u)) => {
                            round_usage = Some(u);
                        }
                        Ok(CoalescedEvent::Finished(summary)) => {
                            fallback.announce_if_needed(
                                &state,
                                conversation_id,
                                message_id,
                                provider_kind,
                                &model_id,
                                assistant_msg.pricing,
                            );
                            if let Some(u) = summary.usage {
                                round_usage = Some(u);
                            }
                            round_finish = Some(summary.finish_reason);
                        }
                        Err(ProviderError::Cancelled) => {
                            progress.meter.finish_interrupted_round(
                                round_usage,
                                &round_text,
                                &round_reasoning,
                            );
                            fallback.restore_primary_if_unannounced(&mut assistant_msg);
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                combine_usage(total_usage, round_usage),
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                        Err(err) => {
                            if cancel.is_cancelled() {
                                progress.meter.finish_interrupted_round(
                                    round_usage,
                                    &round_text,
                                    &round_reasoning,
                                );
                                fallback.restore_primary_if_unannounced(&mut assistant_msg);
                                finalize_cancelled(
                                    &state,
                                    &mut assistant_msg,
                                    combine_usage(total_usage, round_usage),
                                    &progress,
                                    &suppress_events,
                                    &persist_lock,
                                )
                                .await;
                                return;
                            }
                            if err.is_context_length()
                                && auto_context_mode == AutoContextMode::AutoCompact
                                && !auto_compacted_this_turn
                                && round_text.is_empty()
                                && round_reasoning.is_empty()
                                && pending_calls.is_empty()
                            {
                                auto_compacted_this_turn = true;
                                let compacted = compact_history_in_turn(
                                    &state,
                                    InTurnCompactionParams {
                                        conversation_id,
                                        history: &history,
                                        resolved_cfg: &resolved_cfg,
                                        client: &client,
                                        provider_kind,
                                        model_id: &model_id,
                                        params: &params,
                                        target_limit_tokens: effective_context_limit.unwrap_or(0),
                                        image_rule,
                                        tool_output_budget,
                                        cancel: &cancel,
                                    },
                                )
                                .await;
                                if cancel.is_cancelled() {
                                    progress.meter.finish_interrupted_round(
                                        round_usage,
                                        &round_text,
                                        &round_reasoning,
                                    );
                                    fallback.restore_primary_if_unannounced(&mut assistant_msg);
                                    finalize_cancelled(
                                        &state,
                                        &mut assistant_msg,
                                        combine_usage(total_usage, round_usage),
                                        &progress,
                                        &suppress_events,
                                        &persist_lock,
                                    )
                                    .await;
                                    return;
                                }
                                if let Some(result) = compacted {
                                    history = result.history;
                                    let summary_kind = if result.used_offline_fallback {
                                        "using an offline outline and retried"
                                    } else {
                                        "and retried"
                                    };
                                    state.notify(
                                        NotificationLevel::Info,
                                        "Context Auto-Compacted",
                                        format!(
                                            "Summarized {} {summary_kind} ({} -> {} est. tokens).",
                                            shale_ui::theme::count_label(
                                                result.compacted_count as u64,
                                                "earlier message",
                                                "earlier messages",
                                            ),
                                            result.tokens_before,
                                            result.tokens_after,
                                        ),
                                    );
                                    retry_after_compaction = true;
                                    break;
                                }
                            }
                            let error_kind = classify_provider_error(&err, &resolved_cfg);
                            let message = err.to_string();
                            let eligible_for_fallback = should_fall_back(&err.class())
                                || (fallback.active_from_model.is_some()
                                    && err.class() == ProviderErrorClass::ContextTooLong);
                            if round == 0
                                && !is_resumed
                                && !image_output
                                && !emitted_output
                                && eligible_for_fallback
                                && fallback.has_candidates()
                            {
                                fallback.record_failure(
                                    &model_id,
                                    &err,
                                    error_kind.clone(),
                                    message.clone(),
                                );
                                if fallback.active_from_model.is_none() {
                                    fallback.active_from_model = Some(model_id.clone());
                                }
                                if let Some(target) =
                                    fallback.resolve_next(&state, conversation_id).await
                                {
                                    next_target = Some(target);
                                    continue 'fallback;
                                }
                                let (combined, combined_kind) = fallback
                                    .restore_primary_and_format_error(
                                        &mut assistant_msg,
                                        message,
                                        error_kind,
                                    );
                                persist_and_emit_stream_error(
                                    &state,
                                    &mut assistant_msg,
                                    combined,
                                    combined_kind,
                                    total_usage,
                                    &progress,
                                    &suppress_events,
                                    &persist_lock,
                                )
                                .await;
                                return;
                            }
                            let (message, final_error_kind) = if !emitted_output
                                && round == 0
                                && fallback.active_from_model.is_some()
                            {
                                fallback.record_failure(
                                    &model_id,
                                    &err,
                                    error_kind.clone(),
                                    message.clone(),
                                );
                                fallback.restore_primary_and_format_error(
                                    &mut assistant_msg,
                                    message,
                                    error_kind,
                                )
                            } else {
                                (message, Some(error_kind))
                            };
                            persist_and_emit_stream_error(
                                &state,
                                &mut assistant_msg,
                                message,
                                final_error_kind,
                                combine_usage(total_usage, round_usage),
                                &progress,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                            return;
                        }
                    }
                }
                if retry_after_compaction {
                    continue;
                }

                let round_content_end = assistant_msg.content.len();
                let round_index =
                    u32::try_from(resume_point.first_round_index + round).unwrap_or(u32::MAX);
                let round_span = (round_index, round_content_start, round_content_end);
                total_usage = combine_usage(total_usage, round_usage);
                if cancel.is_cancelled() {
                    progress.meter.finish_interrupted_round(
                        round_usage,
                        &round_text,
                        &round_reasoning,
                    );
                } else {
                    // A picture has no speed, but its tokens can be part of the usage.
                    progress
                        .meter
                        .finish_round(round_usage.filter(|_| !image_output));
                }
                if let Some(usage) = &round_usage {
                    state.emit_request_measurement(&assistant_msg, &chat_req, provider_kind, usage);
                }
                state
                    .warn_about_lost_prompt(
                        conversation_id,
                        &resolved_cfg,
                        client.as_ref(),
                        &model_id,
                        local_prompt_tokens(resolved_cfg.kind, &chat_req),
                        round_usage,
                    )
                    .await;
                if round == 0 {
                    state.learn_from_reply(&resolved_cfg, &client, &model_id, &local_runtime);
                }

                if cancel.is_cancelled() {
                    fallback.restore_primary_if_unannounced(&mut assistant_msg);
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        &progress,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }

                // Length and content-filter stops must not run pending tool calls,
                // even when a prefix happens to be a valid JSON object.
                let blocked_reason = match &round_finish {
                    Some(FinishReason::Length | FinishReason::ContextWindow)
                        if !pending_calls.is_empty() =>
                    {
                        Some(TRUNCATED_TOOL_CALL_REASON)
                    }
                    Some(FinishReason::ContentFilter(_)) if !pending_calls.is_empty() => {
                        Some(FILTERED_TOOL_CALL_REASON)
                    }
                    _ => None,
                };
                if let Some(reason) = blocked_reason {
                    for call in pending_calls {
                        let (server_id, tool_name) = match chat_req.resolve_tool(&call.wire_name) {
                            Some(tool_ref) => {
                                (tool_ref.server_id.clone(), tool_ref.tool_name.clone())
                            }
                            None => ("unknown".to_owned(), call.wire_name),
                        };
                        let _refused = record_refused_tool_call(
                            &state,
                            &mut assistant_msg,
                            RefusedToolCallParams {
                                provider_call_id: call.provider_call_id,
                                server_id,
                                tool_name,
                                arguments: call.arguments,
                                provider_state: call.provider_state,
                                round_span,
                                reason,
                            },
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    }
                    persist_and_emit_stream_error(
                        &state,
                        &mut assistant_msg,
                        reason.to_owned(),
                        Some(StreamErrorKind::Other),
                        total_usage,
                        &progress,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }

                // If no tool calls were requested, finish the turn normally.
                if pending_calls.is_empty() {
                    if suppress_events.load(Ordering::SeqCst)
                        || state.is_conversation_deleted(conversation_id)
                    {
                        record_discarded_usage(
                            &state,
                            &assistant_msg,
                            &progress,
                            total_usage,
                            round as u64 + 1,
                        )
                        .await;
                        return;
                    }

                    let latency = progress.message_latency();

                    let counted =
                        RunUsage::of(&progress, &assistant_msg, total_usage, round as u64 + 1);
                    let status = chat_status_for_finish(round_finish.as_ref());
                    assistant_msg.status = status.clone();
                    progress.settle_usage(&mut assistant_msg, total_usage);
                    assistant_msg.latency = Some(latency);

                    if !save_finished_reply(
                        &state,
                        &assistant_msg,
                        &counted,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await
                    {
                        record_discarded_usage(
                            &state,
                            &assistant_msg,
                            &progress,
                            total_usage,
                            round as u64 + 1,
                        )
                        .await;
                        return;
                    }

                    let emitted = state.finalize_stream_and_emit(
                        conversation_id,
                        message_id,
                        &suppress_events,
                        &assistant_msg,
                        CoreEvent::StreamFinished {
                            conversation_id,
                            message_id,
                            usage: assistant_msg.usage,
                            latency: Some(latency),
                            pricing: assistant_msg.pricing,
                            status: status.clone(),
                        },
                    );
                    if emitted {
                        if matches!(&round_finish, Some(FinishReason::Other(r)) if r == PAUSED_TURN_REASON)
                        {
                            state.notify(
                            NotificationLevel::Warning,
                            "Answer May Be Incomplete",
                            "The provider paused this turn during a long web search. Send a follow-up message to continue.",
                        );
                        } else if let MessageStatus::EndedEarly(reason) = &status
                            && !reason.can_continue()
                        {
                            // A reply that can be continued shows its banner and button in the
                            // timeline. The model did nothing unusual, so no toast is needed.
                            state.notify(
                                NotificationLevel::Warning,
                                "Reply Stopped Early",
                                reason.notice(),
                            );
                        }
                        state.record_message_cost(&assistant_msg, counted).await;
                        state
                            .emit_conversation_summary_updated(conversation_id)
                            .await;
                        if let Some(prompt) = first_turn_prompt {
                            maybe_spawn_background_auto_title(
                                Arc::clone(&state),
                                conversation_id,
                                (resolved_cfg.clone(), Arc::clone(&client)),
                                provider_kind,
                                model_id.clone(),
                                (&prompt, &assistant_msg),
                                local_runtime.clone(),
                                local_only,
                            );
                        }
                    }
                    state.retry_unsaved_reply(message_id);
                    return;
                }

                // Do not silently drop tool calls requested on the final allowed round
                // or mark the turn Complete: record each unexecuted call as Denied,
                // pause with a continuable EndedEarly status, and emit a warning notification.
                if round + 1 >= max_rounds {
                    if suppress_events.load(Ordering::SeqCst)
                        || state.is_conversation_deleted(conversation_id)
                    {
                        record_discarded_usage(
                            &state,
                            &assistant_msg,
                            &progress,
                            total_usage,
                            round as u64 + 1,
                        )
                        .await;
                        return;
                    }

                    let reason = format!("max tool rounds ({max_rounds}) reached");
                    let skipped_count = pending_calls.len();
                    for call in pending_calls {
                        let (server_id, tool_name) = match chat_req.resolve_tool(&call.wire_name) {
                            Some(tool_ref) => {
                                (tool_ref.server_id.clone(), tool_ref.tool_name.clone())
                            }
                            None => ("unknown".to_owned(), call.wire_name),
                        };
                        let _refused = record_refused_tool_call(
                            &state,
                            &mut assistant_msg,
                            RefusedToolCallParams {
                                provider_call_id: call.provider_call_id,
                                server_id,
                                tool_name,
                                arguments: call.arguments,
                                provider_state: call.provider_state,
                                round_span,
                                reason: &reason,
                            },
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    }

                    let latency = progress.message_latency();
                    let status = MessageStatus::EndedEarly(StopReason::ToolRoundLimit {
                        limit: u32::try_from(max_rounds).unwrap_or(u32::MAX),
                        skipped_calls: u32::try_from(skipped_count).unwrap_or(u32::MAX),
                    });
                    let counted =
                        RunUsage::of(&progress, &assistant_msg, total_usage, round as u64 + 1);
                    assistant_msg.status = status.clone();
                    progress.settle_usage(&mut assistant_msg, total_usage);
                    assistant_msg.latency = Some(latency);

                    if !save_finished_reply(
                        &state,
                        &assistant_msg,
                        &counted,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await
                    {
                        record_discarded_usage(
                            &state,
                            &assistant_msg,
                            &progress,
                            total_usage,
                            round as u64 + 1,
                        )
                        .await;
                        return;
                    }

                    let emitted = state.finalize_stream_and_emit(
                        conversation_id,
                        message_id,
                        &suppress_events,
                        &assistant_msg,
                        CoreEvent::StreamFinished {
                            conversation_id,
                            message_id,
                            usage: assistant_msg.usage,
                            latency: Some(latency),
                            pricing: assistant_msg.pricing,
                            status,
                        },
                    );
                    if emitted {
                        let warning_msg = format!(
                            "Tool loop stopped: {reason}; {skipped_count} tool {} not executed. Use Continue to grant more rounds.",
                            if skipped_count == 1 {
                                "call was"
                            } else {
                                "calls were"
                            }
                        );
                        state.notify(
                            NotificationLevel::Warning,
                            "Tool Round Limit Reached",
                            warning_msg,
                        );
                        state.record_message_cost(&assistant_msg, counted).await;
                        state
                            .emit_conversation_summary_updated(conversation_id)
                            .await;
                    }
                    state.retry_unsaved_reply(message_id);
                    return;
                }

                // What this reply itself was written from: passages, and results of the
                // provider's own search, also those of the response that made the calls.
                outside_origins.extend(origins_that_suspend_grants(std::slice::from_ref(
                    &assistant_msg,
                )));
                outside_origins.sort_unstable();
                outside_origins.dedup();
                let tool_ctx = ToolRoundContext {
                    conversation_id,
                    message_id,
                    round_span,
                    chat_req: &chat_req,
                    outside_origins: &outside_origins,
                    tool_scope: &tool_scope,
                    web: web.as_ref(),
                    cancel: &cancel,
                    suppress_events: &suppress_events,
                    persist_lock: &persist_lock,
                    running: &running,
                };
                let mut round_records =
                    execute_round_tool_calls(&state, &mut assistant_msg, pending_calls, &tool_ctx)
                        .await;
                if round_records
                    .iter()
                    .any(|rec| rec.server_id != BUILTIN_WEB_SERVER_ID)
                {
                    let auth_states = state.mcp.auth_states();
                    if round_records.iter().any(|rec| {
                        rec.server_id != BUILTIN_WEB_SERVER_ID
                            && auth_states
                                .iter()
                                .any(|a| a.server_id == rec.server_id && a.status.is_some())
                    }) {
                        state.invalidate_mcp_snapshot_secrets();
                    }
                }

                if cancel.is_cancelled() {
                    fallback.restore_primary_if_unannounced(&mut assistant_msg);
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        &progress,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }

                // Append this round's assistant + tool_call results into in-memory history
                // so the next provider round receives exact tool results + replay_state.
                // `round_msg.content` holds only this round's text (not the cumulative
                // `assistant_msg.content`), so clear cumulative content offsets while
                // preserving `provider_state`.
                for rec in &mut round_records {
                    rec.round_index = None;
                    rec.round_content_start = None;
                    rec.round_content_end = None;
                }
                let mut round_msg = Message::assistant(
                    conversation_id,
                    assistant_msg.parent_id,
                    provider_kind,
                    model_id.clone(),
                    round_text,
                    MessageStatus::Complete,
                );
                if !round_reasoning.is_empty() {
                    round_msg.reasoning = Some(round_reasoning);
                }
                round_msg.reasoning_origin.clone_from(&run_origin);
                round_msg.tool_calls = round_records;
                history.push(round_msg);
                round += 1;
            }
            break 'fallback;
        }
    };
    tokio::spawn(with_notice_scope(
        NoticeScope::Conversation(conversation_id),
        run,
    ));
}

#[cfg(test)]
mod tests {
    use shale_core::{Attachment, AttachmentId, AttachmentKind, ConversationId, Message, Role};
    use shale_providers::ProviderError;

    use super::{fallback_reason_label, omit_images_for_text_only_model};

    #[test]
    fn only_images_that_would_be_sent_are_replaced() {
        let conversation = ConversationId::new();
        let message = |role, data: Option<&str>| {
            let mut message = Message::user(conversation, None, "text");
            message.role = role;
            message.attachments = vec![Attachment {
                id: AttachmentId::new(),
                name: "shot.png".into(),
                mime_type: "image/png".into(),
                kind: AttachmentKind::Image,
                size_bytes: 8,
                path: None,
                data_base64: data.map(str::to_owned),
                blob_sha256: None,
            }];
            message
        };
        // ChatGPT and Claude imports store image attachments without data.
        let mut history = [
            message(Role::User, None),
            message(Role::User, Some("")),
            message(Role::Assistant, Some("iVBORw0KGgo=")),
        ];
        assert_eq!(omit_images_for_text_only_model(&mut history), 0);
        assert!(history.iter().all(|m| m.content == "text"));

        let mut history = [message(Role::User, Some("iVBORw0KGgo="))];
        assert_eq!(omit_images_for_text_only_model(&mut history), 1);
        assert!(history[0].attachments.is_empty());
        assert!(history[0].content.contains("does not accept images"));
    }

    #[test]
    fn fallback_reason_label_distinguishes_http_rate_limit_and_quota() {
        for status in [400, 413, 422] {
            for message in [
                "too many tokens per minute",
                "Request too large for gpt-4o on tokens per min (TPM): Limit 30000, Requested 45000.",
                "rate_limit_exceeded: token limit exceeded",
                "RESOURCE_EXHAUSTED: token limit exceeded",
                "too many tokens per day",
            ] {
                let err = ProviderError::Http {
                    status,
                    message: message.into(),
                };
                assert_eq!(fallback_reason_label(&err), "rate limited", "{err:?}");
            }
        }

        for (status, message) in [
            (402, "Insufficient credits: token limit exceeded"),
            (400, "Insufficient credits: too many tokens"),
            (413, "Your credit balance is too low: request too large"),
            (422, "Billing hard limit reached: token limit exceeded"),
            (400, "quota exceeded: token limit exceeded"),
        ] {
            let err = ProviderError::Http {
                status,
                message: message.into(),
            };
            assert_eq!(fallback_reason_label(&err), "out of quota", "{err:?}");
        }

        let context_err = ProviderError::ContextLength {
            message: "This model's maximum context length is 128000 tokens.".into(),
        };
        assert_eq!(fallback_reason_label(&context_err), "context too long");
    }
}
