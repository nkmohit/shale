use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use shale_core::{
    Conversation, ConversationId, CoreEvent, Message, MessageStatus, ModelParams,
    NotificationLevel, PresetId, ProviderId, ProviderKind, ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, PromptReuse, ProviderError, coalesce_stream,
};
use shale_store::Store;
use tokio_util::sync::CancellationToken;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::titles::derive_conversation_title;
use super::*;

pub(super) struct QuickAskRun {
    request_id: u64,
    cancel: CancellationToken,
}

/// RAII cleanup guard clearing `active_quick_ask` when a Quick Ask stream exits.
pub(super) struct QuickAskGuard {
    state: Arc<EngineState>,
    request_id: u64,
}

impl Drop for QuickAskGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.state.active_quick_ask.lock()
            && slot
                .as_ref()
                .is_some_and(|run| run.request_id == self.request_id)
        {
            *slot = None;
        }
    }
}

pub(super) fn dispatch_cancel_quick_ask(state: &Arc<EngineState>, request_id: Option<u64>) {
    if let Ok(mut slot) = state.active_quick_ask.lock()
        && let Some(run) = slot.as_ref()
        && (request_id.is_none() || request_id == Some(run.request_id))
    {
        run.cancel.cancel();
        *slot = None;
    }
}

pub(super) struct QuickAskStreamRequest {
    request_id: u64,
    prompt: String,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
}

pub(super) fn dispatch_run_quick_ask(
    state: &Arc<EngineState>,
    request_id: u64,
    prompt: String,
    provider_id: Option<ProviderId>,
    provider: ProviderKind,
    model_id: String,
    params: ModelParams,
) {
    if prompt.trim().is_empty() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Complete,
        });
        return;
    }

    let cancel = state.shutdown.child_token();
    if let Ok(mut slot) = state.active_quick_ask.lock() {
        let prev = slot.replace(QuickAskRun {
            request_id,
            cancel: cancel.clone(),
        });
        if let Some(prev) = prev {
            prev.cancel.cancel();
        }
    }

    let req = QuickAskStreamRequest {
        request_id,
        prompt,
        provider_id,
        provider,
        model_id,
        params,
    };
    let s = Arc::clone(state);
    tokio::spawn(async move {
        run_quick_ask_stream(s, req, cancel).await;
    });
}

pub(super) fn resolve_active_preset_params(
    store: &Store,
) -> Result<Option<ModelParams>, shale_store::StoreError> {
    let params = store
        .get_setting(ACTIVE_PRESET_SETTING_KEY)?
        .and_then(|raw| raw.parse::<PresetId>().ok())
        .and_then(|pid| {
            store
                .list_presets()
                .ok()?
                .into_iter()
                .find(|p| p.id == pid)
                .map(|p| {
                    let mut params = p.default_params;
                    if params.system_prompt.is_none() && !p.system_prompt.trim().is_empty() {
                        params.system_prompt = Some(p.system_prompt);
                    }
                    params
                })
        });
    Ok(params)
}

pub(super) async fn run_quick_ask_stream(
    state: Arc<EngineState>,
    req: QuickAskStreamRequest,
    cancel: CancellationToken,
) {
    let _guard = QuickAskGuard {
        state: Arc::clone(&state),
        request_id: req.request_id,
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id: req.request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(req.provider_id, req.provider)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    request_id: req.request_id,
                    error: err,
                });
            }
            return;
        }
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            request_id: req.request_id,
            usage: None,
            latency: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    let store = Arc::clone(&state.store);
    let resolved_params = tokio::task::spawn_blocking(move || resolve_active_preset_params(&store))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .unwrap_or(req.params);

    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, req.prompt);
    let chat_req = ChatRequest::new(req.model_id.clone(), vec![user_msg], resolved_params)
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_response_header_timeout(state.response_header_timeout());
    let started = Instant::now();

    let part_stream = match client.stream_chat(chat_req, cancel.clone()).await {
        Ok(s) => s,
        Err(ProviderError::Cancelled) => {
            state.emit(CoreEvent::QuickAskCompleted {
                request_id: req.request_id,
                usage: None,
                latency: None,
                status: MessageStatus::Cancelled,
            });
            return;
        }
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    request_id: req.request_id,
                    error: err.to_string(),
                });
            }
            return;
        }
    };

    let coalesce_cfg = CoalesceConfig::new(req.provider, &req.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(state.cached_pricing(Some(resolved_cfg.id), req.provider, &req.model_id))
        .with_started_at(started);
    let mut stream = coalesce_stream(part_stream, coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;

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
                state.emit(CoreEvent::QuickAskDelta {
                    request_id: req.request_id,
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
            }
            // The summary's latency already accounts for it.
            Ok(CoalescedEvent::OutputStarted) => {}
            Ok(CoalescedEvent::ToolCall { .. }) => {}
            Err(ProviderError::Cancelled) => {
                state.emit(CoreEvent::QuickAskCompleted {
                    request_id: req.request_id,
                    usage: final_usage,
                    latency: final_latency,
                    status: MessageStatus::Cancelled,
                });
                return;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    state.emit(CoreEvent::QuickAskCompleted {
                        request_id: req.request_id,
                        usage: final_usage,
                        latency: final_latency,
                        status: MessageStatus::Cancelled,
                    });
                } else {
                    state.emit(CoreEvent::QuickAskError {
                        request_id: req.request_id,
                        error: err.to_string(),
                    });
                }
                return;
            }
        }
    }

    let status = if cancel.is_cancelled() {
        MessageStatus::Cancelled
    } else {
        MessageStatus::Complete
    };
    state.emit(CoreEvent::QuickAskCompleted {
        request_id: req.request_id,
        usage: final_usage,
        latency: final_latency,
        status,
    });
}

pub(super) struct PromoteQuickAskRequest {
    pub(super) conversation_id: ConversationId,
    pub(super) prompt: String,
    pub(super) response: String,
    pub(super) response_status: Option<MessageStatus>,
    pub(super) unsent_draft: Option<String>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) usage: Option<TokenUsage>,
    pub(super) latency: Option<ResponseLatency>,
}

pub(super) async fn handle_promote_quick_ask(
    state: &Arc<EngineState>,
    req: PromoteQuickAskRequest,
) {
    let PromoteQuickAskRequest {
        conversation_id,
        prompt,
        response,
        response_status,
        unsent_draft,
        provider,
        model_id,
        usage,
        latency,
    } = req;
    let store = Arc::clone(&state.store);
    // A stopped or failed reply can be empty and still be final, so a known status is
    // kept as it is. Only a prompt without any reply is asked here.
    let answer_status = response_status
        .or_else(|| (!response.trim().is_empty()).then_some(MessageStatus::Complete));
    let model_clone = model_id.clone();

    let res = tokio::task::spawn_blocking(move || {
        let title = derive_conversation_title(&prompt).unwrap_or_else(|| "Quick Ask".into());
        let mut conv = Conversation::new(title);
        conv.id = conversation_id;
        let conv_id = conv.id;
        let mut tree = shale_core::ConversationTree::new(conv);
        let user_msg = Message::user(conv_id, None, prompt);
        let u_id = tree.insert_message(user_msg.clone())?;

        let stream_payload = if let Some(status) = answer_status {
            let mut assistant_msg =
                Message::assistant(conv_id, Some(u_id), provider, model_clone, response, status);
            assistant_msg.usage = usage;
            assistant_msg.latency = latency;
            tree.insert_message(assistant_msg)?;
            None
        } else {
            let params = resolve_active_preset_params(&store)?.unwrap_or_default();
            let assistant_msg = Message::assistant(
                conv_id,
                Some(u_id),
                provider,
                model_clone,
                "",
                MessageStatus::Streaming,
            );
            tree.insert_message(assistant_msg.clone())?;
            Some((conv_id, assistant_msg, vec![user_msg], params))
        };

        store.save_tree_with_draft(&tree, unsent_draft.as_deref())?;
        Ok::<_, shale_store::StoreError>((tree, stream_payload))
    })
    .await;

    match res {
        Ok(Ok((tree, stream_payload))) => {
            let promoted_id = tree.conversation().id;
            state.cache_tree(tree.clone());
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversation_summary_updated(promoted_id).await;
            if let Some((conv_id, assistant_msg, history, params)) = stream_payload {
                spawn_assistant_stream(
                    Arc::clone(state),
                    AssistantStreamParams {
                        conversation_id: conv_id,
                        assistant_msg,
                        history,
                        provider_id: None,
                        provider_kind: provider,
                        model_id,
                        params,
                        use_knowledge: false,
                    },
                );
            } else {
                state.notify(
                    NotificationLevel::Success,
                    "Promoted to Chat",
                    "Quick Ask exchange saved as a conversation.",
                );
            }
        }
        Ok(Err(err)) => report_failed_promotion(state, conversation_id, err.to_string()),
        Err(err) => {
            tracing::error!(error = %err, "promote_quick_ask panicked");
            report_failed_promotion(state, conversation_id, "Unexpected internal error".into());
        }
    }
}

/// Tells the window that asked for this save, and shows a toast in the main windows.
fn report_failed_promotion(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    error: String,
) {
    state.emit(CoreEvent::QuickAskPromotionFailed {
        conversation_id,
        error: error.clone(),
    });
    state.notify(NotificationLevel::Error, "Promote Failed", error);
}
