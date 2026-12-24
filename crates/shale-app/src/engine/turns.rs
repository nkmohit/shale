use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    Attachment, AutoTitleMode, Conversation, ConversationId, ConversationTree, CoreEvent,
    FALLBACK_CONVERSATION_TITLE, Message, MessageId, MessageStatus, ModelParams, NotificationLevel,
    ProviderId, ProviderKind, StopReason, TokenUsage, UsageRecord, UsageSource,
    pricing_for_model_at, turn_request_count,
};
use shale_providers::FinishReason;
use tokio::sync::Mutex as AsyncMutex;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::image_metadata::clean_message_images;
use super::images::fit_new_attachments;
use super::titles::derive_conversation_title;
use super::tree_cache::reconcile_tree_in_progress_messages;
use super::turn_meter::TurnMeter;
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
            store.rename_conversation(conversation_id, &derived)?;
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
/// is no message row left to carry its usage, but the tokens were still billed. `requests` is
/// the number of model requests that `usage` sums up.
pub(super) async fn record_discarded_usage(
    state: &Arc<EngineState>,
    message: &Message,
    usage: Option<TokenUsage>,
    requests: u64,
) {
    if let (Some(usage), Some(provider_kind), Some(model_id)) =
        (usage, message.provider_id, message.model_id.clone())
    {
        let occurred_at = message.created_at.min(chrono::Utc::now());
        let cost_usd = pricing_for_model_at(provider_kind, &model_id, occurred_at)
            .map(|pricing| pricing.estimate_turn_cost_usd(&usage, requests));
        state
            .record_ledger_usage(UsageRecord {
                source: UsageSource::Chat,
                provider_kind,
                model_id,
                occurred_at,
                usage,
                cost_usd,
            })
            .await;
    }
}

/// Model requests of a reply that ended without an answer after its last tool results.
fn interrupted_request_count(message: &Message) -> u64 {
    let last_round = message
        .tool_calls
        .iter()
        .map(|call| call.round_index.unwrap_or(0))
        .max();
    turn_request_count(last_round, false)
}

pub(super) async fn finalize_cancelled(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    usage: Option<TokenUsage>,
    turn_meter: &TurnMeter,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    let resolved_usage = resolve_cancelled_usage(usage, assistant_msg);
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        record_discarded_usage(
            state,
            assistant_msg,
            resolved_usage,
            interrupted_request_count(assistant_msg),
        )
        .await;
        return;
    }

    let out_tokens = resolved_usage.map_or(0, |u| u.output_tokens);
    let latency = (turn_meter.received_output() || out_tokens > 0).then(|| turn_meter.latency());
    assistant_msg.status = MessageStatus::Cancelled;
    assistant_msg.usage = resolved_usage;
    assistant_msg.latency = latency;

    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            record_discarded_usage(
                state,
                assistant_msg,
                resolved_usage,
                interrupted_request_count(assistant_msg),
            )
            .await;
            return;
        }
        let store = Arc::clone(&state.store);
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || store.update_message(&snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                record_discarded_usage(
                    state,
                    assistant_msg,
                    resolved_usage,
                    interrupted_request_count(assistant_msg),
                )
                .await;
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
        state.record_message_cost(assistant_msg).await;
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
}

/// Finishes a failed turn. The caller sets `assistant_msg.usage` to whatever the
/// provider already reported, such as earlier tool rounds, so it is counted.
pub(super) async fn persist_and_emit_stream_error(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    error: String,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) -> bool {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        record_discarded_usage(
            state,
            assistant_msg,
            assistant_msg.usage,
            interrupted_request_count(assistant_msg),
        )
        .await;
        return false;
    }

    assistant_msg.status = MessageStatus::Error(error.clone());
    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
            record_discarded_usage(
                state,
                assistant_msg,
                assistant_msg.usage,
                interrupted_request_count(assistant_msg),
            )
            .await;
            return false;
        }
        let store = Arc::clone(&state.store);
        let snap = assistant_msg.clone();
        match tokio::task::spawn_blocking(move || store.update_message(&snap)).await {
            Ok(Ok(())) => {}
            Ok(Err(shale_store::StoreError::NotFound { .. }))
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id) =>
            {
                record_discarded_usage(
                    state,
                    assistant_msg,
                    assistant_msg.usage,
                    interrupted_request_count(assistant_msg),
                )
                .await;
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

    let emitted = state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
        },
    );
    if emitted {
        state.record_message_cost(assistant_msg).await;
    }
    emitted
}

/// Final status of a reply whose stream ended without an error, a user stop, or
/// pending tool calls.
///
/// `Length` still counts as complete here; marking those replies is issue #467.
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
        Some(FinishReason::Stop | FinishReason::Length | FinishReason::ToolCalls) | None => {
            MessageStatus::Complete
        }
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
