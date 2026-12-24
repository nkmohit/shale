use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use futures::StreamExt as _;
use serde_json::Value;
use shale_core::{
    ConversationId, CoreEvent, McpToolSpec, Message, MessageStatus, ModelParams, NotificationLevel,
    ProviderId, ProviderKind, ResponseLatency, Role, TextOrigin, TokenUsage,
    clean_imported_messages, clean_outside_text, origins_that_suspend_grants,
};
use shale_mcp::{ToolOutputBudget, apply_tool_output_budget};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, FinishReason, PAUSED_TURN_REASON, PromptReuse,
    ProviderError, coalesce_stream,
};
use tokio::sync::{Mutex as AsyncMutex, watch};

use super::image_metadata::clean_history_images;
use super::knowledge::{KnowledgeContext, retrieve_knowledge_context};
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

pub(super) fn spawn_assistant_stream(state: Arc<EngineState>, req: AssistantStreamParams) {
    let AssistantStreamParams {
        conversation_id,
        mut assistant_msg,
        mut history,
        provider_id,
        provider_kind,
        model_id,
        params,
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

        let knowledge = if use_knowledge {
            retrieve_knowledge_context(
                &state,
                conversation_id,
                message_id,
                &history,
                &cancel,
                &suppress_events,
            )
            .await
        } else {
            Some(KnowledgeContext::default())
        };
        let Some(mut knowledge) = knowledge else {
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

        // Images are replayed on every turn, and those stored by older versions or imported
        // still hold their metadata. The request and the cached tree get the cleaned image, the
        // stored message does not change. An image that cannot be cleaned is replaced by a note.
        if history.iter().any(|msg| !msg.attachments.is_empty()) {
            let task_state = Arc::clone(&state);
            let cleaned = tokio::task::spawn_blocking(move || {
                let omitted = clean_history_images(&mut history);
                task_state.cache_cleaned_images(conversation_id, &history);
                (history, omitted)
            })
            .await;
            match cleaned {
                Ok((cleaned_history, omitted)) => {
                    history = cleaned_history;
                    if !suppress_events.load(Ordering::SeqCst) {
                        state.notify_images_not_sent(&omitted);
                    }
                }
                Err(err) => {
                    persist_and_emit_stream_error(
                        &state,
                        &mut assistant_msg,
                        format!("Could not remove image metadata: {err}"),
                        &suppress_events,
                        &persist_lock,
                    )
                    .await;
                    return;
                }
            }
        }

        let effective_provider_id = Some(resolved_cfg.id);
        let web = WebTurn::prepare(
            &state,
            client.as_ref(),
            &model_id,
            state.cached_supports_tools(effective_provider_id, provider_kind, &model_id),
            &assistant_msg,
            &history,
            std::mem::take(&mut knowledge.citations),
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
            let budget_report = apply_tool_output_budget(&mut req_history, tool_output_budget);
            clean_imported_messages(&mut req_history);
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

            let mut tools = state.mcp.tools();
            for tool in &mut tools {
                mark_tool_description(tool, &state.mcp.server_label(&tool.server_id));
            }
            if let Some(web) = &web {
                tools.extend(web.tool_specs());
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
            let chat_req = ChatRequest::new(model_id.clone(), req_history, params.clone())
                .with_tools(tools)
                .with_native_web_search(web.as_ref().is_some_and(|w| w.native_search))
                .with_replay_state(replay_state.clone())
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
                    Ok(CoalescedEvent::WebResults) => {
                        save_outside_origin(
                            &state,
                            &mut assistant_msg,
                            TextOrigin::WebPage,
                            &suppress_events,
                            &persist_lock,
                        )
                        .await;
                    }
                    Ok(CoalescedEvent::WebCitation(page)) => {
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
                        }
                    }
                    Ok(CoalescedEvent::ReplayState {
                        provider_call_id,
                        state: replayed,
                    }) => {
                        // In memory only: search results are large, and later
                        // messages do not send them back.
                        replay_state.insert(provider_call_id, replayed);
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
