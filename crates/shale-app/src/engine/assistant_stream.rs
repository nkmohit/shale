use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use futures::StreamExt as _;
use serde_json::Value;
use shale_core::{
    ConversationId, CoreEvent, Message, MessageStatus, ModelParams, NotificationLevel, ProviderId,
    ProviderKind, ResponseLatency, Role, TokenUsage, ToolCallId, ToolCallRecord,
    hidden_images_note,
};
use shale_mcp::{ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, FinishReason, PAUSED_TURN_REASON, PromptReuse,
    ProviderError, coalesce_stream,
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::image_metadata::clean_history_images;
use super::images::{fit_history_images, omitted_images_warning, prepare_history_tool_images};
use super::knowledge::inject_knowledge_context;
use super::mcp::{
    PendingWireToolCall, RefusedToolCallParams, ToolRoundContext, execute_round_tool_calls,
    record_refused_tool_call,
};
use super::streaming::ActiveStreamGuard;
use super::titles::maybe_spawn_background_auto_title;
use super::turns::{combine_usage, finalize_cancelled, persist_and_emit_stream_error};
use super::web_tools::{NATIVE_SEARCH_REFUSED_HINT, WebTurn, is_native_search_refusal};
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
}

/// Replaces the images of all tool results with a note for the model.
fn remove_tool_images(history: &mut [Message]) {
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

pub(super) fn spawn_assistant_stream(state: Arc<EngineState>, req: AssistantStreamParams) {
    let AssistantStreamParams {
        conversation_id,
        mut assistant_msg,
        mut history,
        provider_id,
        provider_kind,
        model_id,
        mut params,
        use_knowledge,
    } = req;
    let message_id = assistant_msg.id;
    let cancel = state.shutdown.child_token();
    let (done_tx, _done_rx) = watch::channel(false);
    let suppress_events = Arc::new(AtomicBool::new(false));
    let persist_lock = Arc::new(AsyncMutex::new(()));

    state.register_conversation_stream(
        conversation_id,
        message_id,
        cancel.clone(),
        done_tx.clone(),
        Arc::clone(&suppress_events),
        Arc::clone(&persist_lock),
    );

    tokio::spawn(async move {
        let _stream_guard = ActiveStreamGuard {
            state: Arc::clone(&state),
            conversation_id,
            message_id,
            done_tx,
            initial_message: assistant_msg.clone(),
            suppress_events: Arc::clone(&suppress_events),
            persist_lock: Arc::clone(&persist_lock),
        };

        let overall_started = Instant::now();
        let mut first_token_ms: Option<u64> = None;
        let mut total_usage: Option<TokenUsage> = None;
        let mut checkpoint_error_reported = false;

        if cancel.is_cancelled() {
            finalize_cancelled(
                &state,
                &mut assistant_msg,
                total_usage,
                first_token_ms,
                overall_started,
                &suppress_events,
                &persist_lock,
            )
            .await;
            return;
        }

        let (resolved_cfg, client) = match state
            .resolve_provider_client(provider_id, provider_kind)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                if cancel.is_cancelled() {
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        first_token_ms,
                        overall_started,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                } else {
                    persist_and_emit_stream_error(
                        &state,
                        &mut assistant_msg,
                        err,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                }
                return;
            }
        };

        let own_system_prompt = params.system_prompt.clone();
        let knowledge_citations = if use_knowledge {
            inject_knowledge_context(
                &state,
                conversation_id,
                message_id,
                &history,
                &mut params,
                &cancel,
                &suppress_events,
            )
            .await
        } else {
            Some(Vec::new())
        };
        let Some(knowledge_citations) = knowledge_citations else {
            finalize_cancelled(
                &state,
                &mut assistant_msg,
                total_usage,
                first_token_ms,
                overall_started,
                &suppress_events,
                &persist_lock,
            )
            .await;
            return;
        };

        let effective_provider_id = Some(resolved_cfg.id);
        let supports_vision =
            state.model_supports_vision(effective_provider_id, provider_kind, &model_id);
        // Images from tools are only sent to models that see.
        let sends_tool_images = supports_vision
            && history
                .iter()
                .flat_map(|msg| &msg.tool_calls)
                .filter_map(|call| call.output.as_ref())
                .any(|output| output.images().next().is_some());

        // Images are replayed on every turn, and this turn may use another provider than
        // the one they were attached for. Fit them once, before the tool rounds.
        if sends_tool_images || history.iter().any(|msg| !msg.attachments.is_empty()) {
            let limits = shale_providers::image_limits(resolved_cfg.kind);
            let fit_cancel = cancel.clone();
            let task_state = Arc::clone(&state);
            let fit_task = tokio::task::spawn_blocking(move || {
                // Clean first: this also turns the picture, so that fitting finds it upright.
                let mut omitted = clean_history_images(&mut history);
                // Fitted pictures must not go in here, their limits belong to one provider.
                task_state.cache_cleaned_images(conversation_id, &history);
                omitted.extend(fit_history_images(&mut history, limits, &fit_cancel));
                if sends_tool_images {
                    omitted.extend(prepare_history_tool_images(
                        &mut history,
                        limits,
                        &fit_cancel,
                    ));
                }
                (history, omitted)
            });
            // Stop ends the turn at once. The task sees the same token and ends soon after.
            let fitted = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                fitted = fit_task => Some(fitted),
            };
            let Some(fitted) = fitted.filter(|_| !cancel.is_cancelled()) else {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            };
            match fitted {
                Ok((fitted_history, omitted)) => {
                    history = fitted_history;
                    if !omitted.is_empty() && !suppress_events.load(Ordering::SeqCst) {
                        state.notify(
                            NotificationLevel::Warning,
                            "Image Not Sent",
                            omitted_images_warning(&omitted),
                        );
                    }
                }
                Err(err) => {
                    persist_and_emit_stream_error(
                        &state,
                        &mut assistant_msg,
                        format!("Could not prepare image attachments: {err}"),
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }
            }
        }

        // Retrieved passages are appended to the system prompt for this turn only.
        let has_turn_only_context = params.system_prompt != own_system_prompt;
        let stable_system_bytes = own_system_prompt
            .filter(|prompt| !prompt.trim().is_empty())
            .map_or(0, |prompt| prompt.len());

        let mut are_tool_images_refused = false;
        let mut has_unsent_image_notice = false;
        let web = WebTurn::prepare(
            &state,
            client.as_ref(),
            &model_id,
            state.cached_supports_tools(effective_provider_id, provider_kind, &model_id),
            &assistant_msg,
            &history,
            knowledge_citations,
        )
        .await;

        let mut replay_state: HashMap<String, Value> = HashMap::new();
        let mut last_persist = Instant::now();
        let max_rounds = state.config.max_tool_rounds.max(1);
        let tool_output_budget = state.config.tool_output_budget.unwrap_or_else(|| {
            ToolOutputBudget::for_context_window(state.cached_context_window(
                effective_provider_id,
                provider_kind,
                &model_id,
            ))
        });

        for round in 0..max_rounds {
            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            }

            let mut req_history = history.clone();
            let sees_tool_images = supports_vision && !are_tool_images_refused;
            if !sees_tool_images {
                // Before the budget, so that images that are not sent take nothing from it.
                remove_tool_images(&mut req_history);
            }
            let budget_report = apply_tool_output_budget(&mut req_history, tool_output_budget);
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

            let mut tools = state.mcp.tools();
            if let Some(web) = &web {
                tools.extend(web.tool_specs());
            }
            let prompt_reuse = if has_turn_only_context {
                PromptReuse::Turn {
                    stable_system_bytes,
                    // Most turns make no tool call, so wait for the first one before
                    // paying for a cache write. The last round has no successor.
                    cache_messages: round > 0 && round + 1 < max_rounds,
                }
            } else {
                PromptReuse::Conversation
            };
            let chat_req = ChatRequest::new(model_id.clone(), req_history, params.clone())
                .with_tools(tools)
                .with_native_web_search(web.as_ref().is_some_and(|w| w.native_search))
                .with_replay_state(replay_state.clone())
                .with_vision(sees_tool_images)
                .with_prompt_reuse(prompt_reuse)
                .with_response_header_timeout(state.response_header_timeout())
                .with_discovered_max_output_tokens(state.cached_max_output_tokens(
                    effective_provider_id,
                    provider_kind,
                    &model_id,
                ));

            let round_started = Instant::now();
            let part_stream = match client.stream_chat(chat_req.clone(), cancel.clone()).await {
                Ok(s) => s,
                Err(ProviderError::Cancelled) => {
                    finalize_cancelled(
                        &state,
                        &mut assistant_msg,
                        total_usage,
                        first_token_ms,
                        overall_started,
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }
                Err(err) => {
                    if cancel.is_cancelled() {
                        finalize_cancelled(
                            &state,
                            &mut assistant_msg,
                            total_usage,
                            first_token_ms,
                            overall_started,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    } else {
                        let mut message = err.to_string();
                        if chat_req.native_web_search && is_native_search_refusal(&err) {
                            message.push_str(NATIVE_SEARCH_REFUSED_HINT);
                        }
                        persist_and_emit_stream_error(
                            &state,
                            &mut assistant_msg,
                            message,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    }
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

            let coalesce_cfg = CoalesceConfig::new(provider_kind, &model_id)
                .with_window(state.config.coalesce_window)
                .with_pricing(state.cached_pricing(effective_provider_id, provider_kind, &model_id))
                .with_started_at(round_started);
            let mut stream = coalesce_stream(part_stream, coalesce_cfg);

            let mut round_text = String::new();
            let mut round_reasoning = String::new();
            let mut pending_calls: Vec<PendingWireToolCall> = Vec::new();
            let mut round_usage: Option<TokenUsage> = None;
            let mut round_finish: Option<FinishReason> = None;

            if round > 0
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
            let round_content_start = assistant_msg.content.len();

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
                    Ok(CoalescedEvent::OutputStarted) => {
                        first_token_ms
                            .get_or_insert_with(|| overall_started.elapsed().as_millis() as u64);
                    }
                    Ok(CoalescedEvent::Delta(delta)) => {
                        if first_token_ms.is_none()
                            && (!delta.text.is_empty()
                                || delta.reasoning.as_deref().is_some_and(|r| !r.is_empty()))
                        {
                            first_token_ms = Some(overall_started.elapsed().as_millis() as u64);
                        }
                        if !delta.text.is_empty() {
                            round_text.push_str(&delta.text);
                            assistant_msg.content.push_str(&delta.text);
                        }
                        if let Some(ref r) = delta.reasoning
                            && !r.is_empty()
                        {
                            round_reasoning.push_str(r);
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
                    Ok(CoalescedEvent::WebCitation(page)) => {
                        if let Some(web) = &web {
                            web.add_native_citation(&state, &page, &suppress_events);
                        }
                    }
                    Ok(CoalescedEvent::ReplayState {
                        provider_call_id,
                        state,
                    }) => {
                        // In memory only: search results are large, and later
                        // messages do not send them back.
                        replay_state.insert(provider_call_id, state);
                    }
                    Ok(CoalescedEvent::Usage(u)) => {
                        round_usage = Some(u);
                    }
                    Ok(CoalescedEvent::Finished(summary)) => {
                        if let Some(u) = summary.usage {
                            round_usage = Some(u);
                        }
                        round_finish = Some(summary.finish_reason);
                    }
                    Err(ProviderError::Cancelled) => {
                        finalize_cancelled(
                            &state,
                            &mut assistant_msg,
                            combine_usage(total_usage, round_usage),
                            first_token_ms,
                            overall_started,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                        return;
                    }
                    Err(err) => {
                        if cancel.is_cancelled() {
                            finalize_cancelled(
                                &state,
                                &mut assistant_msg,
                                combine_usage(total_usage, round_usage),
                                first_token_ms,
                                overall_started,
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        } else {
                            persist_and_emit_stream_error(
                                &state,
                                &mut assistant_msg,
                                err.to_string(),
                                &suppress_events,
                                &persist_lock,
                            )
                            .await;
                        }
                        return;
                    }
                }
            }

            let round_content_end = assistant_msg.content.len();
            let round_index = u32::try_from(round).unwrap_or(u32::MAX);
            let round_span = (round_index, round_content_start, round_content_end);
            total_usage = combine_usage(total_usage, round_usage);

            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                return;
            }

            // Length and content-filter stops must not run pending tool calls,
            // even when a prefix happens to be a valid JSON object.
            let blocked_reason = match round_finish {
                Some(FinishReason::Length) if !pending_calls.is_empty() => {
                    Some(TRUNCATED_TOOL_CALL_REASON)
                }
                Some(FinishReason::ContentFilter) if !pending_calls.is_empty() => {
                    Some(FILTERED_TOOL_CALL_REASON)
                }
                _ => None,
            };
            if let Some(reason) = blocked_reason {
                for call in pending_calls {
                    let (server_id, tool_name) = match chat_req.resolve_tool(&call.wire_name) {
                        Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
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
                assistant_msg.usage = total_usage;
                let emitted = persist_and_emit_stream_error(
                    &state,
                    &mut assistant_msg,
                    reason.to_owned(),
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                if emitted {
                    state.record_message_cost(&assistant_msg).await;
                }
                return;
            }

            // If no tool calls were requested, finish the turn normally.
            if pending_calls.is_empty() {
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id)
                {
                    return;
                }

                let total_ms = overall_started.elapsed().as_millis() as u64;
                let ttft_ms = first_token_ms.unwrap_or(total_ms);
                let out_tokens = total_usage.map_or(0, |u| u.output_tokens);
                let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, out_tokens);

                assistant_msg.status = MessageStatus::Complete;
                assistant_msg.usage = total_usage;
                assistant_msg.latency = Some(latency);

                {
                    let _persist_guard = persist_lock.lock().await;
                    if suppress_events.load(Ordering::SeqCst)
                        || state.is_conversation_deleted(conversation_id)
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
                            state.report_persistence_error(
                                "Failed to persist completed message",
                                err,
                            );
                        }
                        Err(err) => {
                            state.report_persistence_error(
                                "Completed message persistence task failed",
                                err,
                            );
                        }
                    }
                }

                let emitted = state.finalize_stream_and_emit(
                    conversation_id,
                    message_id,
                    &suppress_events,
                    &assistant_msg,
                    CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        usage: total_usage,
                        latency: Some(latency),
                        status: MessageStatus::Complete,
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
                    }
                    state.record_message_cost(&assistant_msg).await;
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                    let user_turn_count = history.iter().filter(|m| m.role == Role::User).count();
                    if user_turn_count == 1
                        && let Some(first_user) = history.iter().find(|m| m.role == Role::User)
                    {
                        maybe_spawn_background_auto_title(
                            Arc::clone(&state),
                            conversation_id,
                            provider_id,
                            provider_kind,
                            model_id.clone(),
                            first_user.content.clone(),
                            assistant_msg.content.clone(),
                        );
                    }
                }
                return;
            }

            // Do not silently drop tool calls requested on the final allowed round
            // or mark the turn Complete: record each unexecuted call as Denied,
            // surface a stream error, and emit a warning notification.
            if round + 1 >= max_rounds {
                if suppress_events.load(Ordering::SeqCst)
                    || state.is_conversation_deleted(conversation_id)
                {
                    return;
                }

                let reason = format!("max tool rounds ({max_rounds}) reached");
                let skipped_count = pending_calls.len();
                for call in pending_calls {
                    let (server_id, tool_name) = match chat_req.resolve_tool(&call.wire_name) {
                        Some(tool_ref) => (tool_ref.server_id.clone(), tool_ref.tool_name.clone()),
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

                let total_ms = overall_started.elapsed().as_millis() as u64;
                let ttft_ms = first_token_ms.unwrap_or(total_ms);
                let out_tokens = total_usage.map_or(0, |u| u.output_tokens);
                let latency = ResponseLatency::from_metrics(ttft_ms, total_ms, out_tokens);

                assistant_msg.usage = total_usage;
                assistant_msg.latency = Some(latency);

                let error_msg = format!(
                    "Tool loop stopped: {reason}; {skipped_count} tool {} not executed.",
                    if skipped_count == 1 {
                        "call was"
                    } else {
                        "calls were"
                    }
                );
                let emitted = persist_and_emit_stream_error(
                    &state,
                    &mut assistant_msg,
                    error_msg.clone(),
                    &suppress_events,
                    &persist_lock,
                )
                .await;
                if emitted {
                    state.notify(
                        NotificationLevel::Warning,
                        "Tool Round Limit Reached",
                        error_msg,
                    );
                    state.record_message_cost(&assistant_msg).await;
                    state
                        .emit_conversation_summary_updated(conversation_id)
                        .await;
                }
                return;
            }

            let tool_ctx = ToolRoundContext {
                conversation_id,
                message_id,
                round_span,
                chat_req: &chat_req,
                web: web.as_ref(),
                cancel: &cancel,
                suppress_events: &suppress_events,
                persist_lock: &persist_lock,
            };
            let mut round_records =
                execute_round_tool_calls(&state, &mut assistant_msg, pending_calls, &tool_ctx)
                    .await;

            if cancel.is_cancelled() {
                finalize_cancelled(
                    &state,
                    &mut assistant_msg,
                    total_usage,
                    first_token_ms,
                    overall_started,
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
            round_msg.tool_calls = round_records;
            history.push(round_msg);
        }
    });
}
