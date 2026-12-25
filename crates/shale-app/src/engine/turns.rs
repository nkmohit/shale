use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::{
    Attachment, AutoTitleMode, Conversation, ConversationId, ConversationTree, CoreEvent,
    EndpointClass, FALLBACK_CONVERSATION_TITLE, Message, MessageId, MessageStatus, ModelBinding,
    ModelParams, NotificationLevel, ProviderConfig, ProviderId, ProviderKind, StopReason,
    StreamErrorKind, TokenUsage,
};
use shale_providers::{FinishReason, ProviderError};
use tokio::sync::Mutex as AsyncMutex;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::drafts::{SendOutcome, end_send};
use super::folder_setup::with_folder_setup;
use super::image_metadata::clean_message_images;
use super::images::fit_new_attachments;
use super::resume::{RunUsage, TurnProgress};
use super::titles::derive_conversation_title;
use super::tool_scope::PendingToolScope;
use super::tree_cache::reconcile_tree_in_progress_messages;
use super::unsaved_replies::save_finished_reply;
use super::*;

pub(super) struct SendMessageParams {
    /// From [`EngineState::begin_send`]; keeps the message in the chat's draft until it is saved.
    pub(super) send_id: u64,
    pub(super) conversation_id: ConversationId,
    pub(super) parent_id: Option<MessageId>,
    pub(super) content: String,
    pub(super) attachments: Vec<Attachment>,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
    pub(super) tool_scope: PendingToolScope,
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
    pub(super) tool_scope: PendingToolScope,
}

pub(super) struct RegenerateParams {
    pub(super) conversation_id: ConversationId,
    pub(super) assistant_message_id: MessageId,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
    pub(super) tool_scope: PendingToolScope,
}

impl EngineState {
    /// Returns the card of a turn and the class of its address, for the record on the chat.
    ///
    /// The class is missing for a picture. That is one turn with another model, which gets only
    /// the prompt, so the chat goes on with its own model and may have run locally.
    async fn choose_turn_provider(
        &self,
        conversation_id: ConversationId,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
        local_only: bool,
    ) -> Result<(Option<ProviderId>, Option<EndpointClass>), String> {
        if self.is_image_output_model(provider_id, provider, model_id) {
            let id = self
                .choose_provider(provider_id, provider, local_only)
                .await?;
            return Ok((id, None));
        }
        let (id, endpoint) = self
            .choose_chat_provider(conversation_id, provider_id, provider, local_only)
            .await?;
        Ok((id, Some(endpoint)))
    }
}

/// Records the model and parameters of a turn on its conversation, so reopening the chat
/// continues with them. Writes only when they changed.
///
/// `provider_id` and `endpoint` are the card that [`EngineState::choose_chat_provider`] accepted
/// for this turn and the class of its address. A turn on a local address marks the chat as local,
/// also if the model stays the same and only the address of its card was edited. A turn never
/// takes that mark away: only a new choice by the user may turn a local chat into a hosted one.
fn bind_turn_selection(
    store: &Store,
    tree: &mut ConversationTree,
    provider_id: Option<ProviderId>,
    endpoint: EndpointClass,
    provider: ProviderKind,
    model_id: &str,
    params: ModelParams,
) -> shale_store::StoreResult<()> {
    let conversation = tree.conversation_mut();
    let bound = conversation.model_binding.as_ref();
    let was_local = bound.is_some_and(|bound| bound.endpoint == Some(EndpointClass::Local));
    let model = ModelBinding {
        provider_id,
        provider,
        model_id: model_id.to_owned(),
        endpoint: Some(if was_local {
            EndpointClass::Local
        } else {
            endpoint
        }),
        scanned_url: None,
        // Still the choice of the user if it is the same model, now linked to its card.
        chosen_by_user: bound.is_some_and(|bound| {
            bound.chosen_by_user
                && bound.provider == provider
                && bound.model_id == model_id
                && (bound.provider_id == provider_id || !bound.names_a_card())
        }),
    };
    if bound == Some(&model) && conversation.model_params.as_ref() == Some(&params) {
        return Ok(());
    }
    store.set_conversation_selection(conversation.id, conversation.preset_id, &model, &params)?;
    conversation.model_binding = Some(model);
    conversation.model_params = Some(params);
    Ok(())
}

pub(super) async fn handle_send_message(state: &Arc<EngineState>, req: SendMessageParams) {
    let SendMessageParams {
        send_id,
        conversation_id,
        parent_id,
        content,
        mut attachments,
        provider_id,
        provider,
        model_id,
        params,
        use_knowledge,
        tool_scope,
    } = req;
    let (provider_id, endpoint) = match state
        .choose_turn_provider(
            conversation_id,
            provider_id,
            provider,
            &model_id,
            params.local_only,
        )
        .await
    {
        Ok(chosen) => chosen,
        Err(reason) => {
            end_send(state, send_id, conversation_id, SendOutcome::Rejected).await;
            state.ask_for_provider(format!("{model_id}: {reason}"));
            return;
        }
    };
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
    let bound_model_id = model_id.clone();
    let params_clone = params.clone();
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
                    let mut conv = Conversation::new("New Chat");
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
        let smaller_images = fit_new_attachments(&mut user_msg.attachments);
        let user_msg = tree.insert_new_message(user_msg)?;
        let user_id = user_msg.id;

        // Snapshot prompt history BEFORE appending the empty assistant placeholder,
        // hydrating attachment blobs only for messages on the active path.
        let mut history: Vec<Message> = tree.active_path(user_id).into_iter().cloned().collect();
        store.hydrate_messages(&mut history)?;

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(user_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_msg = tree.insert_new_message(assistant_msg)?;
        // Before the turn is stored, because a failure after that would hand back a message that is
        // already saved.
        if let Some(endpoint) = endpoint {
            bind_turn_selection(
                &store,
                &mut tree,
                provider_id,
                endpoint,
                provider,
                &bound_model_id,
                params_clone,
            )?;
        }
        // Last of the steps that can fail, because a failure after this would hand back a message
        // that is already saved.
        tree.conversation_mut().updated_at = store.insert_turn(&user_msg, &assistant_msg)?;
        // Here and not after the task: quitting drops the handler but lets this closure finish.
        task_state.finish_send(send_id, conversation_id, SendOutcome::Saved);

        // Auto-title brand new conversations from the first user prompt. Only now, so that a chat
        // never has the title of a message that is not in it. The message is saved, so a failure
        // here must not reject it.
        let mut conversations_changed = created_conversation;
        let existing_title = tree.conversation().title.trim();
        if auto_title_enabled
            && (existing_title.is_empty()
                || existing_title.eq_ignore_ascii_case("new chat")
                || existing_title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE))
            && let Some(derived) = derive_conversation_title(&content_clone)
        {
            match store.set_automatic_title(conversation_id, &derived, user_id) {
                Ok(true) => {
                    tree.conversation_mut().title = derived;
                    conversations_changed = true;
                }
                Ok(false) => {}
                Err(err) => tracing::warn!(error = %err, "could not store an automatic title"),
            }
        }

        Ok::<_, shale_store::StoreError>((
            tree,
            user_msg,
            assistant_msg,
            history,
            conversations_changed,
            omitted_images,
            smaller_images,
        ))
    })
    .await;

    let (
        tree,
        user_msg,
        assistant_msg,
        history,
        conversations_changed,
        omitted_images,
        smaller_images,
    ) = match prep {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Send Failed",
                format!("Could not save message: {err}"),
            );
            end_send(state, send_id, conversation_id, SendOutcome::Rejected).await;
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "send_message preparation panicked");
            state.notify(
                NotificationLevel::Error,
                "Send Failed",
                "Could not save message: unexpected internal error",
            );
            end_send(state, send_id, conversation_id, SendOutcome::Rejected).await;
            return;
        }
    };

    state.clear_conversation_deleted(conversation_id);
    let conversation = tree.conversation().clone();
    let params = with_folder_setup(state, &conversation, params).await;
    state.cache_loaded_tree_if_fresh(tree, stamp);
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(user_msg),
    });
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(assistant_msg.clone()),
    });
    state.emit(CoreEvent::ConversationUpdated { conversation });
    state.notify_images_not_sent(&omitted_images);
    state.notify_images_made_smaller(&smaller_images);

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
            tool_scope,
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
        tool_scope,
    } = req;
    let (provider_id, endpoint) = match state
        .choose_turn_provider(
            conversation_id,
            provider_id,
            provider,
            &model_id,
            params.local_only,
        )
        .await
    {
        Ok(chosen) => chosen,
        Err(reason) => {
            state.emit(CoreEvent::EditRejected {
                conversation_id,
                target_message_id,
                content: new_content,
                attachments,
            });
            state.ask_for_provider(format!("{model_id}: {reason}"));
            return;
        }
    };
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
    let bound_model_id = model_id.clone();
    let params_clone = params.clone();
    let (rejected_content, rejected_attachments) = (new_content.clone(), attachments.clone());

    let prep = tokio::task::spawn_blocking(move || {
        let omitted_images = clean_message_images(&mut new_content, &mut attachments);
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&task_state, &mut tree)?;
        let smaller_images = fit_new_attachments(&mut attachments);
        let branched_id = tree.edit_and_branch(target_message_id, new_content, attachments)?;
        let branched_msg = tree.get(branched_id).cloned().ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(branched_id))
        })?;

        let mut history: Vec<Message> =
            tree.active_path(branched_id).into_iter().cloned().collect();
        store.hydrate_messages(&mut history)?;

        let assistant_msg = Message::assistant(
            conversation_id,
            Some(branched_id),
            provider,
            model_clone,
            "",
            MessageStatus::Streaming,
        );
        let assistant_msg = tree.insert_new_message(assistant_msg)?;
        // Before the turn is stored, because a failure after that would hand back a message that is
        // already saved.
        if let Some(endpoint) = endpoint {
            bind_turn_selection(
                &store,
                &mut tree,
                provider_id,
                endpoint,
                provider,
                &bound_model_id,
                params_clone,
            )?;
        }
        tree.conversation_mut().updated_at = store.insert_turn(&branched_msg, &assistant_msg)?;

        Ok::<_, shale_store::StoreError>((
            tree,
            assistant_msg,
            history,
            omitted_images,
            smaller_images,
        ))
    })
    .await;

    let saved = match prep {
        Ok(Ok(tuple)) => Ok(tuple),
        Ok(Err(err)) => Err(err.to_string()),
        Err(err) => {
            tracing::error!(error = %err, "edit_and_branch preparation panicked");
            Err("unexpected internal error".to_owned())
        }
    };
    let (tree, assistant_msg, history, omitted_images, smaller_images) = match saved {
        Ok(tuple) => tuple,
        Err(error) => {
            state.notify(NotificationLevel::Error, "Edit & Branch Failed", error);
            state.emit(CoreEvent::EditRejected {
                conversation_id,
                target_message_id,
                content: rejected_content,
                attachments: rejected_attachments,
            });
            return;
        }
    };

    let conversation = tree.conversation().clone();
    let params = with_folder_setup(state, &conversation, params).await;
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    state.emit(CoreEvent::ConversationUpdated { conversation });
    state.emit(CoreEvent::ConversationLoaded {
        tree: Box::new(tree),
    });
    state.notify_images_not_sent(&omitted_images);
    state.notify_images_made_smaller(&smaller_images);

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
            tool_scope,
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
        tool_scope,
    } = req;
    // The request for the running picture has left and will be billed. Cancelling it for a
    // second click would pay twice. Every window sends its commands to this engine, one
    // after the other for each conversation, so this also covers a click in another window.
    if state.is_generating_image(conversation_id) {
        state.notify(
            NotificationLevel::Info,
            "Image in Progress",
            "This chat is still generating an image. Wait for it or stop it first.",
        );
        return;
    }
    let (provider_id, endpoint) = match state
        .choose_turn_provider(
            conversation_id,
            provider_id,
            provider,
            &model_id,
            params.local_only,
        )
        .await
    {
        Ok(chosen) => chosen,
        Err(reason) => {
            state.ask_for_provider(format!("{model_id}: {reason}"));
            return;
        }
    };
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
    let bound_model_id = model_id.clone();
    let params_clone = params.clone();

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

        let mut history: Vec<Message> = match parent_id {
            Some(pid) => tree.active_path(pid).into_iter().cloned().collect(),
            None => Vec::new(),
        };
        store.hydrate_messages(&mut history)?;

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
        if let Some(endpoint) = endpoint {
            bind_turn_selection(
                &store,
                &mut tree,
                provider_id,
                endpoint,
                provider,
                &bound_model_id,
                params_clone,
            )?;
        }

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

    let conversation = tree.conversation().clone();
    let params = with_folder_setup(state, &conversation, params).await;
    state.cache_loaded_tree_if_fresh(tree.clone(), stamp);
    state.emit(CoreEvent::ConversationUpdated { conversation });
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
            tool_scope,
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
                // Output tokens were estimated locally, so any earlier billed cost is incomplete.
                usage.provider_cost_usd = None;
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
            provider_cost_usd: None,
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
    let out_tokens = if assistant_msg.generated_image_count() > 0 {
        0
    } else {
        run_usage.map_or(0, |u| u.output_tokens)
    };
    let latency = if progress.meter.received_output() || out_tokens > 0 {
        Some(progress.message_latency())
    } else {
        assistant_msg.latency
    };
    let counted = RunUsage::of(progress, assistant_msg, run_usage, requests);
    assistant_msg.status = MessageStatus::Cancelled;
    progress.settle_usage(assistant_msg, run_usage);
    assistant_msg.latency = latency;

    if !save_finished_reply(
        state,
        assistant_msg,
        &counted,
        suppress_events,
        persist_lock,
    )
    .await
    {
        record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
        return;
    }

    let emitted = state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: assistant_msg.usage,
            latency,
            pricing: assistant_msg.pricing,
            status: MessageStatus::Cancelled,
        },
    );
    if emitted {
        state.record_message_cost(assistant_msg, counted).await;
        state
            .emit_conversation_summary_updated(conversation_id)
            .await;
    }
    state.retry_unsaved_reply(message_id);
}

/// Classifies a provider error using the resolved provider configuration.
pub(super) fn classify_provider_error(
    err: &ProviderError,
    cfg: &ProviderConfig,
) -> StreamErrorKind {
    let is_local = cfg.kind.is_local() || cfg.endpoint_class() == EndpointClass::Local;
    err.classify(Some(cfg.kind), Some(&cfg.base_url), is_local)
}

/// Stores and announces a failed run. Returns `false` if events are suppressed.
///
/// A run that was resuming a reply puts the earlier status back and reports the
/// failure as a notification. The text is still a usable partial reply, and an
/// `Error` status would take away the **Continue** button needed to retry.
///
/// `run_usage` is whatever the provider already reported for this run, such as earlier
/// tool rounds, so it is counted.
#[allow(clippy::too_many_arguments)]
pub(super) async fn persist_and_emit_stream_error(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    error: String,
    error_kind: Option<StreamErrorKind>,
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
    progress.settle_usage(assistant_msg, run_usage);
    let resumed_status = progress.resumed_status();
    if let Some(status) = &resumed_status {
        assistant_msg.status = status.clone();
        assistant_msg.error_kind = None;
    } else {
        assistant_msg.status = MessageStatus::Error(error.clone());
        assistant_msg.error_kind = error_kind.clone();
    }
    if !save_finished_reply(
        state,
        assistant_msg,
        &counted,
        suppress_events,
        persist_lock,
    )
    .await
    {
        record_discarded_usage(state, assistant_msg, progress, run_usage, requests).await;
        return false;
    }

    let event = match &resumed_status {
        Some(status) => CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            usage: assistant_msg.usage,
            latency: assistant_msg.latency,
            pricing: assistant_msg.pricing,
            status: status.clone(),
        },
        None => CoreEvent::StreamError {
            conversation_id,
            message_id,
            error: error.clone(),
            error_kind,
            usage: assistant_msg.usage,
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
    state.retry_unsaved_reply(message_id);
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
