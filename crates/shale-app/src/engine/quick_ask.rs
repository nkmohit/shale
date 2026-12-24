use std::sync::Arc;
use std::time::Instant;

use shale_core::{
    Conversation, ConversationId, CoreEvent, InstructionLayers, Message, MessageStatus,
    ModelBinding, ModelParams, NotificationLevel, PresetId, ProviderId, ProviderKind, ReplyPricing,
    ResponseLatency, TokenUsage, UsageRecord, UsageSource, WindowId, resolve_instructions,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, PromptReuse, ProviderError, coalesce_stream,
};
use tokio_util::sync::CancellationToken;

use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::local_runtime::local_prompt_tokens;
use super::providers::complete_binding;
use super::streaming::next_stream_event;
use super::titles::derive_conversation_title;
use super::tool_scope::PendingToolScope;
use super::turns::status_for_finish;
use super::*;

pub(super) struct QuickAskRun {
    request_id: u64,
    cancel: CancellationToken,
}

/// RAII cleanup guard clearing the window's `active_quick_asks` entry when a Quick Ask stream exits.
pub(super) struct QuickAskGuard {
    state: Arc<EngineState>,
    window_id: WindowId,
    request_id: u64,
}

impl Drop for QuickAskGuard {
    fn drop(&mut self) {
        if let Ok(mut runs) = self.state.active_quick_asks.lock()
            && runs
                .get(&self.window_id)
                .is_some_and(|run| run.request_id == self.request_id)
        {
            runs.remove(&self.window_id);
        }
        if std::thread::panicking() {
            self.state.emit(CoreEvent::QuickAskError {
                window_id: self.window_id,
                request_id: self.request_id,
                error: STREAM_PANIC_ERROR.to_owned(),
            });
        }
    }
}

pub(super) fn dispatch_cancel_quick_ask(
    state: &Arc<EngineState>,
    window_id: WindowId,
    request_id: Option<u64>,
) {
    if let Ok(mut runs) = state.active_quick_asks.lock()
        && let Some(run) = runs.get(&window_id)
        && (request_id.is_none() || request_id == Some(run.request_id))
    {
        run.cancel.cancel();
        runs.remove(&window_id);
    }
}

pub(super) struct QuickAskStreamRequest {
    pub(super) window_id: WindowId,
    pub(super) request_id: u64,
    pub(super) prompt: String,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) params: ModelParams,
}

/// Starts a Quick Ask stream, superseding only an earlier run from the same window.
pub(super) fn dispatch_run_quick_ask(state: &Arc<EngineState>, req: QuickAskStreamRequest) {
    if req.prompt.trim().is_empty() {
        state.emit(CoreEvent::QuickAskCompleted {
            window_id: req.window_id,
            request_id: req.request_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Complete,
        });
        return;
    }

    let cancel = state.shutdown.child_token();
    if let Ok(mut runs) = state.active_quick_asks.lock() {
        let prev = runs.insert(
            req.window_id,
            QuickAskRun {
                request_id: req.request_id,
                cancel: cancel.clone(),
            },
        );
        if let Some(prev) = prev {
            prev.cancel.cancel();
        }
    }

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
                    let local_only = p.stays_local();
                    // Quick Ask belongs to no chat and no folder.
                    let system_prompt = resolve_instructions(InstructionLayers {
                        preset: Some(&p),
                        ..InstructionLayers::default()
                    })
                    .system_prompt();
                    ModelParams {
                        system_prompt,
                        local_only,
                        ..p.default_params
                    }
                })
        });
    Ok(params)
}

pub(super) async fn run_quick_ask_stream(
    state: Arc<EngineState>,
    req: QuickAskStreamRequest,
    cancel: CancellationToken,
) {
    let running = state.running_work.begin();
    let _guard = QuickAskGuard {
        state: Arc::clone(&state),
        window_id: req.window_id,
        request_id: req.request_id,
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            window_id: req.window_id,
            request_id: req.request_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    let (resolved_cfg, client) = match state
        .resolve_provider_client(req.provider_id, req.provider, req.params.local_only)
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    window_id: req.window_id,
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    window_id: req.window_id,
                    request_id: req.request_id,
                    error: err,
                });
            }
            return;
        }
    };

    if cancel.is_cancelled() {
        state.emit(CoreEvent::QuickAskCompleted {
            window_id: req.window_id,
            request_id: req.request_id,
            usage: None,
            latency: None,
            pricing: None,
            status: MessageStatus::Cancelled,
        });
        return;
    }

    if state.is_image_output_model(Some(resolved_cfg.id), req.provider, &req.model_id) {
        state.emit(CoreEvent::QuickAskError {
            window_id: req.window_id,
            request_id: req.request_id,
            error: format!(
                "{} generates images, which Quick Ask cannot show. Use it in Chat or pick another model.",
                req.model_id
            ),
        });
        return;
    }

    // The window sends the parameters it shows. The stored active preset is only the default for
    // new chats and may differ from the open chat.
    let local_runtime = state
        .local_runtime(&resolved_cfg, &client, &req.model_id)
        .await;
    let synthetic_conv = ConversationId::new();
    let user_msg = Message::user(synthetic_conv, None, req.prompt);
    let chat_req = ChatRequest::new(req.model_id.clone(), vec![user_msg], req.params.clone())
        .with_prompt_reuse(PromptReuse::OneOff)
        .with_local_runtime(local_runtime.num_ctx, local_runtime.keep_loaded)
        .with_response_header_timeout(state.response_header_timeout());
    let sent_tokens = local_prompt_tokens(resolved_cfg.kind, &chat_req);
    let started = Instant::now();

    let part_stream = match client.stream_chat(chat_req, cancel.clone()).await {
        Ok(s) => s,
        Err(ProviderError::Cancelled) => {
            state.emit(CoreEvent::QuickAskCompleted {
                window_id: req.window_id,
                request_id: req.request_id,
                usage: None,
                latency: None,
                pricing: None,
                status: MessageStatus::Cancelled,
            });
            return;
        }
        Err(err) => {
            if cancel.is_cancelled() {
                state.emit(CoreEvent::QuickAskCompleted {
                    window_id: req.window_id,
                    request_id: req.request_id,
                    usage: None,
                    latency: None,
                    pricing: None,
                    status: MessageStatus::Cancelled,
                });
            } else {
                state.emit(CoreEvent::QuickAskError {
                    window_id: req.window_id,
                    request_id: req.request_id,
                    error: err.to_string(),
                });
            }
            return;
        }
    };

    let pricing = state.reply_pricing(&resolved_cfg, &req.model_id);
    state.notify_ignored_params(&*client, &req.model_id, &req.params);

    let coalesce_cfg = CoalesceConfig::new(req.provider, &req.model_id)
        .with_window(state.config.coalesce_window)
        .with_pricing(state.cached_pricing(&resolved_cfg, req.provider, &req.model_id))
        .with_started_at(started);
    let mut stream = coalesce_stream(running.note_data_from(part_stream), coalesce_cfg);

    let mut final_usage = None;
    let mut final_latency = None;
    let mut finish_reason = None;

    // `Some(error)` when the provider failed, `None` when the stream ended or
    // was cancelled. Every exit falls through to the recording step below.
    let failure = loop {
        let Some(item) = next_stream_event(&mut stream, &cancel).await else {
            break None;
        };
        match item {
            Ok(CoalescedEvent::Delta(delta)) => {
                state.emit(CoreEvent::QuickAskDelta {
                    window_id: req.window_id,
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
                finish_reason = Some(summary.finish_reason);
            }
            Ok(CoalescedEvent::TextWasReasoning) => {
                state.emit(CoreEvent::QuickAskTextWasReasoning {
                    window_id: req.window_id,
                    request_id: req.request_id,
                });
            }
            Ok(
                CoalescedEvent::ToolCall { .. }
                | CoalescedEvent::WebResults
                | CoalescedEvent::WebCitation(_)
                | CoalescedEvent::Image(_)
                | CoalescedEvent::ReplayState { .. },
            ) => {}
            Err(err) => break Some(err),
        }
    };

    let cancelled = cancel.is_cancelled() || matches!(failure, Some(ProviderError::Cancelled));
    if failure.is_none() {
        state
            .warn_about_lost_prompt(
                synthetic_conv,
                &resolved_cfg,
                client.as_ref(),
                &req.model_id,
                sent_tokens,
                final_usage,
            )
            .await;
    }
    match failure {
        Some(err) if !cancelled => state.emit(CoreEvent::QuickAskError {
            window_id: req.window_id,
            request_id: req.request_id,
            error: err.to_string(),
        }),
        _ => state.emit(CoreEvent::QuickAskCompleted {
            window_id: req.window_id,
            request_id: req.request_id,
            usage: final_usage,
            latency: final_latency,
            pricing,
            status: if cancelled {
                MessageStatus::Cancelled
            } else {
                status_for_finish(finish_reason.as_ref())
            },
        }),
    }

    if let Some(usage) = final_usage {
        let cost_usd = match pricing {
            Some(pricing) => pricing.cost_usd(&usage, 1),
            None => state.discovered_cost(&resolved_cfg, req.provider, &req.model_id, &usage),
        };
        state
            .record_ledger_usage(UsageRecord {
                source: UsageSource::QuickAsk,
                provider_kind: req.provider,
                model_id: req.model_id,
                occurred_at: chrono::Utc::now(),
                usage,
                generated_images: 0,
                cost_usd,
                pricing,
            })
            .await;
    }
}

pub(super) struct PromoteQuickAskRequest {
    /// Window that asked for the promotion (`None` is the primary window).
    pub(super) window_id: Option<WindowId>,
    pub(super) conversation_id: ConversationId,
    pub(super) prompt: String,
    pub(super) response: String,
    pub(super) response_status: Option<MessageStatus>,
    pub(super) unsent_draft: Option<String>,
    pub(super) preset_id: Option<PresetId>,
    pub(super) model: ModelBinding,
    /// `None` means those of the active preset.
    pub(super) params: Option<ModelParams>,
    pub(super) usage: Option<TokenUsage>,
    pub(super) latency: Option<ResponseLatency>,
    pub(super) pricing: Option<ReplyPricing>,
}

pub(super) async fn handle_promote_quick_ask(
    state: &Arc<EngineState>,
    req: PromoteQuickAskRequest,
) {
    let PromoteQuickAskRequest {
        window_id,
        conversation_id,
        prompt,
        response,
        response_status,
        unsent_draft,
        preset_id,
        model,
        params,
        usage,
        latency,
        pricing,
    } = req;
    let store = Arc::clone(&state.store);
    // A stopped or failed reply can be empty and still be final, so a known status is
    // kept as it is. Only a prompt without any reply is asked here.
    let answer_status = response_status
        .or_else(|| (!response.trim().is_empty()).then_some(MessageStatus::Complete));

    let res = tokio::task::spawn_blocking(move || {
        let title = derive_conversation_title(&prompt).unwrap_or_else(|| "Quick Ask".into());
        let mut conv = Conversation::new(title);
        conv.id = conversation_id;
        // Follow-ups must go to the model that answered, not to whichever model is
        // globally active.
        let model = complete_binding(&store, model)?;
        let (provider, model_clone) = (model.provider, model.model_id.clone());
        let params = match params {
            Some(params) => params,
            None => resolve_active_preset_params(&store)?.unwrap_or_default(),
        };
        conv.preset_id = preset_id;
        conv.model_binding = Some(model);
        conv.model_params = Some(params.clone());
        let conv_id = conv.id;
        let mut tree = shale_core::ConversationTree::new(conv);
        let user_msg = Message::user(conv_id, None, prompt);
        let user_msg = tree.insert_new_message(user_msg)?;
        let u_id = user_msg.id;

        let stream_payload = if let Some(status) = answer_status {
            let mut assistant_msg =
                Message::assistant(conv_id, Some(u_id), provider, model_clone, response, status);
            assistant_msg.usage = usage;
            assistant_msg.latency = latency;
            assistant_msg.pricing = pricing;
            tree.insert_new_message(assistant_msg)?;
            None
        } else {
            let assistant_msg = Message::assistant(
                conv_id,
                Some(u_id),
                provider,
                model_clone,
                "",
                MessageStatus::Streaming,
            );
            let assistant_msg = tree.insert_new_message(assistant_msg)?;
            Some((conv_id, assistant_msg, vec![user_msg], params))
        };

        // The answer's usage was recorded when the Quick Ask finished.
        store.save_tree_with_counted_usage(&tree, unsent_draft.as_deref())?;
        Ok::<_, shale_store::StoreError>((tree, stream_payload))
    })
    .await;

    match res {
        Ok(Ok((tree, stream_payload))) => {
            let promoted_id = tree.conversation().id;
            let binding = tree.conversation().model_binding.clone();
            state.cache_tree(tree.clone());
            state.emit(CoreEvent::ConversationLoaded {
                tree: Box::new(tree),
            });
            state.emit_conversation_summary_updated(promoted_id).await;
            if let Some((conv_id, assistant_msg, history, params)) = stream_payload
                && let Some(binding) = binding
            {
                spawn_assistant_stream(
                    Arc::clone(state),
                    AssistantStreamParams {
                        conversation_id: conv_id,
                        assistant_msg,
                        history,
                        provider_id: binding.provider_id,
                        provider_kind: binding.provider,
                        model_id: binding.model_id,
                        params,
                        use_knowledge: false,
                        resumed: None,
                        tool_scope,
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
        Ok(Err(err)) => {
            report_failed_promotion(state, window_id, conversation_id, err.to_string());
        }
        Err(err) => {
            tracing::error!(error = %err, "promote_quick_ask panicked");
            report_failed_promotion(
                state,
                window_id,
                conversation_id,
                "Unexpected internal error".into(),
            );
        }
    }
}

/// Tells the window that asked for this save, and shows a toast in the main windows.
pub(super) fn report_failed_promotion(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    conversation_id: ConversationId,
    error: String,
) {
    state.emit(CoreEvent::ConversationLoadFailed {
        window_id,
        conversation_id,
    });
    state.emit(CoreEvent::QuickAskPromotionFailed {
        conversation_id,
        error: error.clone(),
    });
    state.notify(NotificationLevel::Error, "Promote Failed", error);
}
