use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use shale_core::{
    Attachment, AutoTitleMode, Conversation, ConversationId, ConversationTree, CoreEvent,
    FALLBACK_CONVERSATION_TITLE, Message, MessageId, MessageStatus, ModelParams, ModelPricing,
    NotificationLevel, ProviderId, ProviderKind, ResponseLatency, TokenUsage,
    estimate_cost_with_pricing,
};
use tokio::sync::Mutex as AsyncMutex;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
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
        attachments,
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

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let content_clone = content.clone();
    let model_clone = model_id.clone();
    let auto_title_enabled = state.current_preferences().auto_title_mode != AutoTitleMode::Off
        && !state.is_manually_renamed(conversation_id);

    let prep = tokio::task::spawn_blocking(move || {
        let (mut tree, created_conversation) = match cached {
            Some(tree) => (tree, false),
            None => match store.load_tree(conversation_id) {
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
            reconcile_tree_in_progress_messages(&store, &mut tree)?;
        }
        let effective_parent = if created_conversation {
            None
        } else {
            parent_id.or(tree.conversation().active_leaf)
        };

        let mut user_msg = Message::user(conversation_id, effective_parent, content_clone);
        user_msg.attachments = attachments;
        let user_id = tree.insert_message(user_msg.clone())?;
        store.insert_message(&user_msg)?;

        // Auto-title brand new conversations from the first user prompt.
        let mut conversations_changed = created_conversation;
        let existing_title = tree.conversation().title.trim();
        if auto_title_enabled
            && (existing_title.is_empty()
                || existing_title.eq_ignore_ascii_case("new chat")
                || existing_title.eq_ignore_ascii_case(FALLBACK_CONVERSATION_TITLE))
            && let Some(derived) = derive_conversation_title(&user_msg.content)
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
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

        Ok::<_, shale_store::StoreError>((
            tree,
            user_msg,
            assistant_msg,
            history,
            conversations_changed,
        ))
    })
    .await;

    let (tree, user_msg, assistant_msg, history, conversations_changed) = match prep {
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
    state.cache_tree_if_fresh(tree, epoch);
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(user_msg),
    });
    state.emit(CoreEvent::MessageAdded {
        conversation_id,
        message: Box::new(assistant_msg.clone()),
    });
    state.emit(CoreEvent::ConversationUpdated { conversation: conv });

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
        new_content,
        attachments,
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

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&store, &mut tree)?;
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
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

        Ok::<_, shale_store::StoreError>((tree, assistant_msg, history))
    })
    .await;

    let (tree, assistant_msg, history) = match prep {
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

    state.cache_tree_if_fresh(tree.clone(), epoch);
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

    let (cached, epoch) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let model_clone = model_id.clone();

    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&store, &mut tree)?;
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
        let assistant_id = tree.insert_message(assistant_msg.clone())?;
        store.insert_message(&assistant_msg)?;
        store.set_active_leaf(conversation_id, Some(assistant_id))?;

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

    state.cache_tree_if_fresh(tree.clone(), epoch);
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

/// Usage and cost of one assistant turn, summed over its provider requests.
///
/// The price is looked up once, when the turn starts, so a model refresh or a
/// price change never alters the cost of a turn already under way. Each request
/// is priced on its own because that is how providers bill tool rounds.
#[derive(Debug, Clone)]
pub(super) struct TurnSpend {
    provider_kind: ProviderKind,
    model_id: String,
    pub(super) pricing: Option<ModelPricing>,
    pub(super) usage: Option<TokenUsage>,
    pub(super) cost_usd: Option<f64>,
}

impl TurnSpend {
    pub(super) fn new(
        provider_kind: ProviderKind,
        model_id: impl Into<String>,
        pricing: Option<ModelPricing>,
    ) -> Self {
        Self {
            provider_kind,
            model_id: model_id.into(),
            pricing,
            usage: None,
            cost_usd: None,
        }
    }

    /// Adds the usage reported by one provider request, if any.
    pub(super) fn add_request(&mut self, usage: Option<TokenUsage>) {
        let Some(usage) = usage else {
            return;
        };
        let request_cost = self.price(&usage);
        self.cost_usd = match self.usage {
            // One price applies to the whole turn, so either every request has
            // a cost or none does.
            Some(_) => self.cost_usd.zip(request_cost).map(|(a, b)| a + b),
            None => request_cost,
        };
        self.usage = Some(self.usage.map_or(usage, |total| total + usage));
    }

    /// Usage and cost for a turn cancelled with `assistant_msg` as its partial
    /// reply, including output the provider had not reported yet.
    pub(super) fn resolve_cancelled(
        &self,
        assistant_msg: &Message,
    ) -> (Option<TokenUsage>, Option<f64>) {
        let Some(resolved) = resolve_cancelled_usage(self.usage, assistant_msg) else {
            return (None, None);
        };
        let reported_output = self.usage.map_or(0, |u| u.output_tokens);
        let unreported = TokenUsage {
            output_tokens: resolved.output_tokens.saturating_sub(reported_output),
            ..TokenUsage::default()
        };
        let cost_usd = self
            .price(&unreported)
            .map(|extra| self.cost_usd.unwrap_or(0.0) + extra);
        (Some(resolved), cost_usd)
    }

    fn price(&self, usage: &TokenUsage) -> Option<f64> {
        estimate_cost_with_pricing(self.pricing, self.provider_kind, &self.model_id, usage)
    }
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
    let est_content = shale_core::estimate_tokens(&assistant_msg.content) as u64;
    let est_reasoning = assistant_msg
        .reasoning
        .as_deref()
        .map_or(0, |r| shale_core::estimate_tokens(r) as u64);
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

pub(super) async fn finalize_cancelled(
    state: &Arc<EngineState>,
    assistant_msg: &mut Message,
    spend: &TurnSpend,
    first_token_ms: Option<u64>,
    started: Instant,
    suppress_events: &AtomicBool,
    persist_lock: &AsyncMutex<()>,
) {
    let conversation_id = assistant_msg.conversation_id;
    let message_id = assistant_msg.id;
    if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id) {
        return;
    }

    let (resolved_usage, resolved_cost) = spend.resolve_cancelled(assistant_msg);
    let out_tokens = resolved_usage.map_or(0, |u| u.output_tokens);
    let total_ms = started.elapsed().as_millis() as u64;
    let latency = if first_token_ms.is_some() || out_tokens > 0 {
        Some(ResponseLatency::from_metrics(
            first_token_ms.unwrap_or(total_ms),
            total_ms,
            out_tokens,
        ))
    } else {
        None
    };
    assistant_msg.status = MessageStatus::Cancelled;
    assistant_msg.usage = resolved_usage;
    assistant_msg.cost_usd = resolved_cost;
    assistant_msg.latency = latency;

    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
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
            cost_usd: resolved_cost,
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
        return false;
    }

    assistant_msg.status = MessageStatus::Error(error.clone());
    {
        let _persist_guard = persist_lock.lock().await;
        if suppress_events.load(Ordering::SeqCst) || state.is_conversation_deleted(conversation_id)
        {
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

    state.finalize_stream_and_emit(
        conversation_id,
        message_id,
        suppress_events,
        assistant_msg,
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
        },
    )
}
