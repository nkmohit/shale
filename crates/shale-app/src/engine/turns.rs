use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    Attachment, AutoTitleMode, Conversation, ConversationId, ConversationTree, CoreEvent,
    FALLBACK_CONVERSATION_TITLE, Message, MessageId, MessageStatus, ModelParams, NotificationLevel,
    ProviderId, ProviderKind, StopReason, TokenUsage,
};
use shale_providers::FinishReason;
use tokio::sync::Mutex as AsyncMutex;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::image_metadata::clean_message_images;
use super::images::fit_new_attachments;
use super::resume::{RunUsage, TurnProgress};
use super::titles::derive_conversation_title;
use super::tree_cache::reconcile_tree_in_progress_messages;
use super::*;

pub(super) struct SendMessageParams {
    pub(super) conversation_id: ConversationId,
    pub(super) parent_id: Option<MessageId>,
    pub(super) content: String,
    pub(super) attachments: Vec<Attachment>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
}

pub(super) struct EditAndBranchParams {
    pub(super) conversation_id: ConversationId,
    pub(super) target_message_id: MessageId,
    pub(super) new_content: String,
    pub(super) attachments: Vec<Attachment>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
}

pub(super) struct RegenerateParams {
    pub(super) conversation_id: ConversationId,
    pub(super) assistant_message_id: MessageId,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
}

pub(super) async fn handle_send_message(state: &Arc<EngineState>, req: SendMessageParams) {
    let SendMessageParams {
        conversation_id,
        parent_id,
        content,
        mut attachments,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    } = req;
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by new message",
        )
        .await;

    let (cached, stamp) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let task_state = Arc::clone(state);
    let content_clone = content.clone();
    let model_clone = model_id.clone();
    let auto_title_enabled = state.current_preferences().auto_title_mode != AutoTitleMode::Off
        && !state.is_manually_renamed(conversation_id);

    let prep = tokio::task::spawn_blocking(move || {
        // The title is made from what the user wrote, without notes about images.
        let mut stored_content = content_clone.clone();
        let omitted_images = clean_message_images(&mut stored_content, &mut attachments);
        let (mut tree, created_conversation) = match cached {
            Some(tree) => (tree, false),
            None => match task_state.load_tree_blocking(conversation_id) {
                Ok(tree) => (tree, false),
                Err(shale_store::StoreError::NotFound { .. }) => {
                    let title = if auto_title_enabled {
                        derive_conversation_title(&content_clone)
                            .unwrap_or_else(|| "New Chat".into())
                    } else {
                        "New Chat".into()
                    };
                    let mut conv = Conversation::new(title);
                    conv.id = conversation_id;
                    store.create_conversation(&conv)?;
                    (ConversationTree::new(conv), true)
                }
                Err(err) => return Err(err),
            },
        };
        if !created_conversation {
            reconcile_tree_in_progress_messages(&task_state, &mut tree)?;
        }
        let effective_parent = if created_conversation {
            None
        } else {
            parent_id.or(tree.conversation().active_leaf)
        };

        let mut user_msg = Message::user(conversation_id, effective_parent, stored_content);
        user_msg.attachments = attachments;
        fit_new_attachments(&mut user_msg.attachments);
        let user_msg = tree.insert_new_message(user_msg)?;
        let user_id = user_msg.id;
        store.insert_message(&user_msg)?;

        // Auto-title brand new conversations from the first user prompt.
        let mut conversations_changed = created_conversation;
        let existing_title = tree.conversation().title.trim();
        if auto_title_enabled
            && (existing_title.is_empty()
                || existing_title.eq_ignore_ascii_case("new chat")
                || existing_title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE))
            && let Some(derived) = derive_conversation_title(&content_clone)
        {
            tree.conversation_mut().title = derived.clone();
            store.set_automatic_title(conversation_id, &derived, user_id)?;
            conversations_changed = true;
        }

        // Snapshot prompt history BEFORE appending the empty assistant placeholder.
        let history: Vec<Message> = tree.active_path(user_id).into_iter().cloned().collect();

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(user_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_msg = tree.insert_new_message(assistant_msg)?;
        tree.conversation_mut().updated_at = store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_msg.id))?;

        Ok::<_, shale_store::StoreError>((
            tree,
            user_msg,
            assistant_msg,
            history,
            conversations_changed,
            omitted_images,
        ))
    })
    .await;

    let (tree, user_msg, assistant_msg, history, conversations_changed, omitted_images) = match prep
    {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Send Failed",
                format!("Could not save message: {err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "send_message preparation panicked");
            return;
        }
    };

    state.clear_conversation_deleted(conversation_id);
    let conv = tree.conversation().clone();
    state.cache_loaded_tree_if_fresh(tree, stamp);
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(user_msg),
    });
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(assistant_msg.clone()),
    });
    state.emit(CoreEvent::ConversationUpdated { conversation: conv });
    state.notify_images_not_sent(&omitted_images);

    spawn_assistant_stream(
        Arc::clone(state),
        AssistantStreamParams {
            conversation_id,
            assistant_msg,
            history,
            provider_id,
            provider_kind: provider,
            model_id,
            params,
            use_knowledge,
            resumed: None,
        },
    );

    if conversations_changed {
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
}

pub(super) async fn handle_edit_and_branch(state: &Arc<EngineState>, req: EditAndBranchParams) {
    let EditAndBranchParams {
        conversation_id,
        target_message_id,
        mut new_content,
        mut attachments,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    } = req;
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by edit and branch",
        )
        .await;

    let (cached, stamp) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let task_state = Arc::clone(state);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let omitted_images = clean_message_images(&mut new_content, &mut attachments);
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&task_state, &mut tree)?;
        fit_new_attachments(&mut attachments);
        let branched_id = tree.edit_and_branch(target_message_id, new_content, attachments)?;
        let branched_msg = tree.get(branched_id).cloned().ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(branched_id))
        })?;
        store.insert_message(&branched_msg)?;

        let history: Vec<Message> = tree.active_path(branched_id).into_iter().cloned().collect();

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(branched_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_msg = tree.insert_new_message(assistant_msg)?;
        tree.conversation_mut().updated_at = store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_msg.id))?;

        Ok::<_, shale_store::StoreError>((tree, assistant_msg, history, omitted_images))
    })
    .await;

    let (tree, assistant_msg, history, omitted_images) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Edit & Branch Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "edit_and_branch preparation panicked");
            return;
        }
    };

    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    state.emit(CoreEvent::ConversationUpdated {
        conversation: tree.conversation().clone(),
    });
    state.emit(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    state.notify_images_not_sent(&omitted_images);

    spawn_assistant_stream(
        Arc::clone(state),
        AssistantStreamParams {
            conversation_id,
            assistant_msg,
            history,
            provider_id,
            provider_kind: provider,
            model_id,
            params,
            use_knowledge,
            resumed: None,
        },
    );
}

pub(super) async fn handle_regenerate(state: &Arc<EngineState>, req: RegenerateParams) {
    let RegenerateParams {
        conversation_id,
        assistant_message_id,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
    } = req;
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by regenerate",
        )
        .await;

    let (cached, stamp) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let task_state = Arc::clone(state);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&task_state, &mut tree)?;
        let target = tree.get(assistant_message_id).ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(
                assistant_message_id,
            ))
        })?;
        let parent_id = target.parent_id;

        let history: Vec<Message> = match parent_id {
            Some(pid) => tree.active_path(pid).into_iter().cloned().collect(),
            None => Vec::new(),
        };

        let assistant_msg = Message::assistant(
            conversation_id,
            parent_id,
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_msg = tree.insert_new_message(assistant_msg)?;
        tree.conversation_mut().updated_at = store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_msg.id))?;

        Ok::<_, shale_store::StoreError>((tree, assistant_msg, history))
    })
    .await;

    let (tree, assistant_msg, history) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Regenerate Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "regenerate preparation panicked");
            return;
        }
    };

    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    state.emit(CoreEvent::ConversationUpdated {
        conversation: tree.conversation().clone(),
    });
    state.emit(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });

    spawn_assistant_stream(
        Arc::clone(state),
        AssistantStreamParams {
            conversation_id,
            assistant_msg,
            history,
            provider_id,
            provider_kind: provider,
            model_id,
            params,
            use_knowledge,
            resumed: None,
        },
    );
}

/// Resolves token usage for a cancelled stream turn.
///
/// Prefers provider-reported usage when output tokens were already reported;
/// otherwise estimates partial output (and reasoning) tokens from the text
/// received so far so session usage, cost summaries, and throughput remain
/// accurate after pressing Stop mid-stream.
pub(super) fn resolve_cancelled_usage(
    provider_usage: Option<TokenUsage>,
    assistant_msg: &Message,
) -> Option<TokenUsage> {
    resolve_partial_usage(
        provider_usage,
        &assistant_msg.content,
        assistant_msg.reasoning.as_deref(),
    )
}

/// Text-based core of [`resolve_cancelled_usage`], shared with Arena columns,
/// which are not [`Message`]s.
pub(super) fn resolve_partial_usage(
    provider_usage: Option<TokenUsage>,
    content: &str,
    reasoning: Option<&str>,
) -> Option<TokenUsage> {
    let est_content = shale_core::estimate_tokens(content) as u64;
    let est_reasoning = reasoning.map_or(0, |r| shale_core::estimate_tokens(r) as u64);
    let est_output = est_content.saturating_add(est_reasoning);

    match provider_usage {
        Some(mut usage) => {
            if usage.output_tokens == 0 && est_output > 0 {
                usage.output_tokens = est_output;
                if usage.reasoning_tokens == 0 && est_reasoning > 0 {
                    usage.reasoning_tokens = est_reasoning;
                }
            }
            Some(usage)
        }
        None if est_output > 0 => Some(TokenUsage {
            input_tokens: 0,
            output_tokens: est_output,
            reasoning_tokens: est_reasoning,
            cached_tokens: 0,
            cache_creation_tokens: 0,
        }),
        None => None,
    }
}

/// Records a finished, stopped or failed reply whose conversation was deleted mid-stream. There
/// is no message row left to carry its usage, but the tokens were still billed. `usage` is what
/// this run used, and `requests` is the number of model requests that it sums up.
pub(super) async fn record_discarded_usage(
    state: &Arc<EngineState>,
    message: &Message,
    progress: &TurnProgress,
    usage: Option<TokenUsage>,
    requests: u64,
) {
    if let Some(record) = progress.usage_record(message, usage, requests) {
        state.record_ledger_usage(record).await;
    }
}

pub(super) async fn finalize_cancelled(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    usage: Option<TokenUsage>,
    progress: &TurnProgress,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    let run_usage = progress.cancelled_run_usage(usage, assistant_msg);
    let requests = progress.interrupted_request_count(assistant_msg);
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
        return;
    }

    // `assistant_msg.latency` is `None` unless this run was resuming a reply.
    let out_tokens = run_usage.map_or(0, |u| u.output_tokens);
    let latency = if progress.meter.received_output() || out_tokens > 0 {
        Some(progress.message_latency())
    } else {
        assistant_msg.latency
    };
    let resolved_usage = progress.message_usage(run_usage);
    let counted = RunUsage::of(progress, assistant_msg, run_usage, requests);
    assistant_msg.status = MessageStatus::Cancelled;
    assistant_msg.usage = resolved_usage;
    assistant_msg.latency = latency;

    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
            return;
        }
        let store = Arc::clone(&state.store);
        let to_save = counted.clone();
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || to_save.save(&store, &snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
                return;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist cancelled message", err);
            }
            Err(err) => {
                state.report_persistence_error("Cancelled message persistence task failed", err);
            }
        }
    }

    let emitted = state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: resolved_usage,
            latency,
            status: MessageStatus::Cancelled,
        },
    );
    if emitted {
        state.record_message_cost(assistant_msg, counted).await;
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
}

/// Stores and announces a failed run. Returns `false` if events are suppressed.
///
/// A run that was resuming a reply puts the earlier status back and reports the
/// failure as a notification. The text is still a usable partial reply, and an
/// `Error` status would take away the **Continue** button needed to retry.
///
/// `run_usage` is whatever the provider already reported for this run, such as earlier
/// tool rounds, so it is counted.
pub(super) async fn persist_and_emit_stream_error(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    error: String,
    run_usage: Option<TokenUsage>,
    progress: &TurnProgress,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> bool {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    let requests = progress.interrupted_request_count(assistant_msg);
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
        return false;
    }

    let counted = RunUsage::of(progress, assistant_msg, run_usage, requests);
    assistant_msg.usage = progress.message_usage(run_usage);
    let resumed_status = progress.resumed_status();
    assistant_msg.status = resumed_status
        .clone()
        .unwrap_or_else(|| MessageStatus::Error(error.clone()));
    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
            return false;
        }
        let store = Arc::clone(&state.store);
        let to_save = counted.clone();
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || to_save.save(&store, &snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
                return false;
            }
            Ok(Err(err)) => {
                state.report_persistence_error("Failed to persist stream error state", err);
            }
            Err(err) => {
                state.report_persistence_error("Stream error persistence task failed", err);
            }
        }
    }

    let event = match &resumed_status {
        Some(status) => CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: assistant_msg.usage,
            latency: assistant_msg.latency,
            status: status.clone(),
        },
        None => CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: error.clone(),
        },
    };
    let emitted = state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        event,
    );
    if emitted {
        state.record_message_cost(assistant_msg, counted).await;
        if resumed_status.is_some() {
            state.notify(NotificationLevel::Error, "Continue Failed", error);
        }
    }
    emitted
}

/// Final status of an answer whose stream ended without an error, a user stop, or
/// pending tool calls.
///
/// Arena and Quick Ask use this directly. An answer cut off by a token limit still
/// counts as complete there, because it can be compared, picked, and opened in chat.
/// Chat replies use [`chat_status_for_finish`].
pub(super) fn status_for_finish(finish: Option<&FinishReason>) -> MessageStatus {
    match finish {
        Some(FinishReason::ContentFilter(reason)) => {
            MessageStatus::EndedEarly(StopReason::ContentFilter {
                provider_reason: reason.clone(),
            })
        }
        Some(FinishReason::Other(reason)) => MessageStatus::EndedEarly(StopReason::Other {
            provider_reason: reason.clone(),
        }),
        Some(
            FinishReason::Stop
            | FinishReason::Length
            | FinishReason::ContextWindow
            | FinishReason::ToolCalls,
        )
        | None => MessageStatus::Complete,
    }
}

/// [`status_for_finish`] for a chat reply, which is also marked when a token limit
/// cut it off.
pub(super) fn chat_status_for_finish(finish: Option<&FinishReason>) -> MessageStatus {
    match finish {
        Some(FinishReason::Length) => MessageStatus::EndedEarly(StopReason::OutputLimit),
        Some(FinishReason::ContextWindow) => MessageStatus::EndedEarly(StopReason::ContextWindow),
        other => status_for_finish(other),
    }
}

pub(super) fn combine_usage(a: Option<TokenUsage>, b: Option<TokenUsage>) -> Option<TokenUsage> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}
