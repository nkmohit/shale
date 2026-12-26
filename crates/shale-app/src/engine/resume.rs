//! Resumes an assistant reply that stopped early inside the same message.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use shale_core::{
    ConversationId, ConversationTree, CoreEvent, EndpointClass, GenerationSample, Message,
    MessageId, MessageStatus, ModelBinding, ModelParams, ModelPricing, NotificationLevel,
    ProviderId, ProviderKind, ReplyPricing, ResponseLatency, Role, TokenUsage, UsageRecord,
    UsageSource, estimate_cost_with_images_at, pricing_for_model_at, reply_cost_usd,
    turn_request_count,
};

use super::EngineState;
use super::assistant_stream::{AssistantStreamParams, spawn_assistant_stream};
use super::folder_setup::with_folder_setup;
use super::tool_scope::PendingToolScope;
use super::tree_cache::reconcile_tree_in_progress_messages;
use super::turn_meter::TurnMeter;
use super::turns::{combine_usage, resolve_cancelled_usage, resolve_partial_usage};

/// Request-only user turn that asks the model to pick up its cut-off text.
///
/// It is never stored or shown. A trailing assistant message (prefill) would
/// avoid it, but several providers refuse a request that ends with one:
///
/// - Claude 4.6 and later return a 400 error and ask for a final `user` message:
///   <https://platform.claude.com/docs/en/build-with-claude/working-with-messages>
/// - Gemini 3.6 Flash and 3.5 Flash-Lite return a 400 error when the last turn is the model's:
///   <https://ai.google.dev/gemini-api/docs/generate-content/whats-new-gemini-3.6>
///
/// A final user turn is an ordinary multi-turn request, which every provider accepts.
pub(super) const RESUME_INSTRUCTION: &str = "Your previous reply was cut off before it was finished. Continue it from exactly where it stopped, even in the middle of a word, sentence, or code block. Output only the text that comes next: do not repeat earlier text, do not add an introduction or apology, and do not reopen a code block that is already open.";

/// What a reply already held when **Continue** resumed it.
pub(super) struct ResumedReply {
    status: MessageStatus,
    usage: Option<TokenUsage>,
    pricing: Option<ReplyPricing>,
    /// Rates that `pricing` stands for, `None` if they are unknown.
    rates: Option<ModelPricing>,
    latency: Option<ResponseLatency>,
    content_len: usize,
    reasoning_len: usize,
    first_round_index: usize,
}

impl ResumedReply {
    pub(super) fn capture(message: &Message) -> Self {
        Self {
            status: message.status.clone(),
            usage: message.usage,
            pricing: message.pricing,
            rates: message
                .provider_id
                .zip(message.model_id.as_deref())
                .and_then(|(provider, model_id)| {
                    rates_of(message.pricing, provider, model_id, message.created_at)
                }),
            latency: message.latency,
            content_len: message.content.len(),
            reasoning_len: message.reasoning.as_deref().map_or(0, str::len),
            first_round_index: ResumePoint::of(message).first_round_index,
        }
    }
}

/// Returns the rates that a saved price stands for: its own, or those of the model name.
fn rates_of(
    pricing: Option<ReplyPricing>,
    provider: ProviderKind,
    model_id: &str,
    at: DateTime<Utc>,
) -> Option<ModelPricing> {
    match pricing {
        Some(ReplyPricing::Rates(rates)) => Some(rates),
        Some(ReplyPricing::Unknown) => None,
        None => pricing_for_model_at(provider, model_id, at),
    }
}

/// Timing of one streaming run plus the earlier part of the reply it extends.
pub(super) struct TurnProgress {
    pub(super) meter: TurnMeter,
    resumed: Option<ResumedReply>,
    /// Price of this run alone, once its card is known.
    run_pricing: Option<Option<ReplyPricing>>,
}

impl TurnProgress {
    pub(super) fn new(resumed: Option<ResumedReply>) -> Self {
        Self {
            meter: TurnMeter::start(),
            resumed,
            run_pricing: None,
        }
    }

    /// Records the price of this run, for its entry in the ledger, and sets the one of `message`.
    ///
    /// A message holds one price for its whole usage. If the earlier part of a resumed reply had
    /// another one, the cost of the message is unknown rather than wrong.
    pub(super) fn set_run_pricing(
        &mut self,
        message: &mut Message,
        run_pricing: Option<ReplyPricing>,
        provider: ProviderKind,
        model_id: &str,
    ) {
        self.run_pricing = Some(run_pricing);
        let is_other_price = self.resumed.as_ref().is_some_and(|earlier| {
            earlier.usage.is_some()
                && earlier.pricing != run_pricing
                && earlier.rates != rates_of(run_pricing, provider, model_id, Utc::now())
        });
        message.pricing = if is_other_price {
            Some(ReplyPricing::Unknown)
        } else {
            run_pricing
        };
    }

    /// Sets the usage of the whole message. A resumed run that used nothing also leaves the
    /// price of the earlier part as it was.
    pub(super) fn settle_usage(&self, message: &mut Message, run_usage: Option<TokenUsage>) {
        message.usage = self.message_usage(run_usage);
        if let Some(earlier) = &self.resumed
            && run_usage.is_none()
            && earlier.usage.is_some()
        {
            message.pricing = earlier.pricing;
        }
    }

    /// Returns `true` if this run extends a reply that already existed.
    pub(super) fn is_resumed(&self) -> bool {
        self.resumed.is_some()
    }

    /// Status to restore when this run fails, if it was extending a reply.
    pub(super) fn resumed_status(&self) -> Option<MessageStatus> {
        self.resumed.as_ref().map(|r| r.status.clone())
    }

    /// Usage already counted for this message before the run started.
    pub(super) fn earlier_usage(&self) -> Option<TokenUsage> {
        self.resumed.as_ref().and_then(|r| r.usage)
    }

    /// Whole-message usage: the earlier part plus `run_usage`.
    pub(super) fn message_usage(&self, run_usage: Option<TokenUsage>) -> Option<TokenUsage> {
        combine_usage(self.earlier_usage(), run_usage)
    }

    /// Usage of a stopped run, estimated from the text this run added when the
    /// provider did not report it.
    pub(super) fn cancelled_run_usage(
        &self,
        provider_usage: Option<TokenUsage>,
        message: &Message,
    ) -> Option<TokenUsage> {
        match &self.resumed {
            None => resolve_cancelled_usage(provider_usage, message),
            Some(earlier) => resolve_partial_usage(
                provider_usage,
                message
                    .content
                    .get(earlier.content_len..)
                    .unwrap_or_default(),
                message
                    .reasoning
                    .as_deref()
                    .and_then(|r| r.get(earlier.reasoning_len..)),
            ),
        }
    }

    /// Whole-message latency. A resumed reply keeps its first TTFT, and its
    /// throughput covers the generation time of both parts.
    pub(super) fn message_latency(&self) -> ResponseLatency {
        let run = self.meter.latency();
        let Some((earlier, latency)) = self.resumed.as_ref().and_then(|r| Some((r, r.latency?)))
        else {
            return run;
        };
        let mut generation = self.meter.finished_rounds();
        // Only the rate of the earlier part is stored. Its visible tokens give the time back.
        if let (Some(rate), Some(usage)) = (latency.measured_tokens_per_sec(), earlier.usage) {
            let tokens = usage.output_tokens.saturating_sub(usage.reasoning_tokens);
            generation += GenerationSample {
                tokens,
                streaming_ms: (tokens as f64 * 1000.0 / rate).round() as u64,
            };
        }
        ResponseLatency::from_generation(
            latency.ttft_ms,
            latency.total_ms.saturating_add(run.total_ms),
            Some(generation),
        )
    }

    /// Model requests of a run that ended without an answer after its last tool results.
    pub(super) fn interrupted_request_count(&self, message: &Message) -> u64 {
        let first_round = self.resumed.as_ref().map_or(0, |r| {
            u32::try_from(r.first_round_index).unwrap_or(u32::MAX)
        });
        let last_round = message
            .tool_calls
            .iter()
            .filter_map(|call| call.round_index.unwrap_or(0).checked_sub(first_round))
            .max();
        turn_request_count(last_round, false)
    }

    /// Ledger entry for `usage` of this run alone, which sums up `requests` model requests.
    /// A resumed run is dated to now, because its money was not spent with the first part.
    pub(super) fn usage_record(
        &self,
        message: &Message,
        usage: Option<TokenUsage>,
        requests: u64,
    ) -> Option<UsageRecord> {
        let pricing = self.run_pricing.unwrap_or(message.pricing);
        let now = Utc::now();
        let occurred_at = if self.is_resumed() {
            now
        } else {
            message.created_at.min(now)
        };
        let (usage, provider_kind, model_id) =
            (usage?, message.provider_id?, message.model_id.clone()?);
        let generated_images = message.generated_image_count();
        let cost_usd = usage.billed_cost_usd().or_else(|| {
            if pricing.is_none() && generated_images > 0 {
                estimate_cost_with_images_at(
                    provider_kind,
                    &model_id,
                    &usage,
                    generated_images,
                    occurred_at,
                )
            } else {
                reply_cost_usd(
                    pricing,
                    provider_kind,
                    &model_id,
                    &usage,
                    requests,
                    occurred_at,
                )
            }
        });
        Some(UsageRecord {
            source: UsageSource::Chat,
            provider_kind,
            model_id,
            occurred_at,
            usage,
            generated_images,
            cost_usd,
            pricing,
        })
    }
}

/// How the usage of a finished run gets into the spending totals.
#[derive(Clone)]
pub(super) enum RunUsage {
    /// The entry of the message itself covers it.
    WholeMessage,
    /// The run resumed a reply whose earlier usage is already counted. Only this is new.
    Added(Option<Box<UsageRecord>>),
}

impl RunUsage {
    pub(super) fn of(
        progress: &TurnProgress,
        message: &Message,
        run_usage: Option<TokenUsage>,
        requests: u64,
    ) -> Self {
        if progress.is_resumed() {
            Self::Added(
                progress
                    .usage_record(message, run_usage, requests)
                    .map(Box::new),
            )
        } else {
            Self::WholeMessage
        }
    }

    /// Writes the final state of `message` together with its usage.
    pub(super) fn save(
        &self,
        store: &shale_store::Store,
        message: &Message,
    ) -> shale_store::StoreResult<()> {
        match self {
            Self::WholeMessage => store.update_message(message),
            Self::Added(added) => store.update_continued_message(message, added.as_deref()),
        }
    }
}

/// How the first round of a run joins the text already in the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResumePoint {
    /// Index for the run's first tool round, after any recorded rounds.
    pub(super) first_round_index: usize,
    /// Offset of text that belongs to no recorded tool round. The run extends
    /// it, so the first round's text span starts here.
    pub(super) open_text_start: usize,
    /// `true` when the message ends in unfinished text, so new text must be
    /// appended without a paragraph break.
    pub(super) mid_text: bool,
}

impl ResumePoint {
    pub(super) fn of(message: &Message) -> Self {
        let first_round_index = message
            .tool_calls
            .iter()
            .filter_map(|call| call.round_index)
            .max()
            .map_or(0, |last| last as usize + 1);
        let recorded_end = message
            .tool_calls
            .iter()
            .filter_map(|call| call.round_content_end)
            .max()
            .unwrap_or(0);
        let open_text = message.content.get(recorded_end..).unwrap_or_default();
        // The engine separates rounds with a blank line that is not model text.
        let separator_len = if recorded_end > 0 && open_text.starts_with("\n\n") {
            2
        } else {
            0
        };
        Self {
            first_round_index,
            open_text_start: message.content.len() - open_text.len() + separator_len,
            mid_text: !open_text.trim().is_empty(),
        }
    }
}

/// Request-only user turn sent when continuing a turn paused at the tool-round cap.
pub(super) fn tool_round_resume_instruction(max_rounds: usize) -> String {
    format!(
        "The previous tool-calling loop paused after reaching its round limit. You now have {max_rounds} additional tool {word}. Continue from where you left off. Do not repeat tool calls that already succeeded; tool calls stopped by the previous round limit were not executed.",
        word = if max_rounds == 1 { "round" } else { "rounds" },
    )
}

/// Appends the partial reply to the request history so the model can extend it.
pub(super) fn push_resume_context(
    history: &mut Vec<Message>,
    partial: &Message,
    mid_text: bool,
    tool_round_limit_budget: Option<usize>,
) {
    if partial.content.trim().is_empty() && partial.tool_calls.is_empty() {
        // Stopped before any answer text: the original prompt is enough.
        return;
    }
    let mut partial = partial.clone();
    partial.status = MessageStatus::Complete;
    let (conversation_id, partial_id) = (partial.conversation_id, partial.id);
    history.push(partial);
    if let Some(budget) = tool_round_limit_budget {
        history.push(Message::user(
            conversation_id,
            Some(partial_id),
            tool_round_resume_instruction(budget),
        ));
    } else if mid_text {
        // After tool results the model simply takes its next turn, as in a tool loop.
        history.push(Message::user(
            conversation_id,
            Some(partial_id),
            RESUME_INSTRUCTION,
        ));
    }
}

/// Returns the prompt when `history` holds exactly one user turn.
pub(super) fn only_user_prompt(history: &[Message]) -> Option<Message> {
    let mut prompts = history.iter().filter(|m| m.role == Role::User);
    match (prompts.next(), prompts.next()) {
        (Some(first), None) => Some(first.clone()),
        _ => None,
    }
}

pub(super) struct ContinueReplyParams {
    pub(super) conversation_id: ConversationId,
    pub(super) assistant_message_id: MessageId,
    pub(super) provider_id: Option<ProviderId>,
    pub(super) params: ModelParams,
    pub(super) use_knowledge: bool,
    pub(super) tool_scope: PendingToolScope,
}

/// Records that a turn of the chat ran on a local address, as `bind_turn_selection` does for a
/// new turn. The model of the chat stays, because "Continue" does not change it. Returns whether
/// the chat changed.
fn mark_chat_as_local(
    store: &shale_store::Store,
    tree: &mut ConversationTree,
) -> shale_store::StoreResult<bool> {
    let conversation = tree.conversation_mut();
    let Some(binding) = conversation
        .model_binding
        .as_mut()
        .filter(|binding| binding.endpoint != Some(EndpointClass::Local))
    else {
        return Ok(false);
    };
    let marked = ModelBinding {
        endpoint: Some(EndpointClass::Local),
        ..binding.clone()
    };
    // The parameters stay as they are. Without any, the chat still follows its preset.
    store.set_conversation_model(conversation.id, &marked)?;
    *binding = marked;
    Ok(true)
}

pub(super) async fn handle_continue_reply(state: &Arc<EngineState>, req: ContinueReplyParams) {
    let ContinueReplyParams {
        conversation_id,
        assistant_message_id,
        provider_id,
        params,
        use_knowledge,
        tool_scope,
    } = req;
    // A double click must not stop and restart the run that the first click began.
    if state.is_message_streaming(conversation_id, assistant_message_id) {
        return;
    }
    // Checked before anything is stopped or stored, so that the reply can still be continued.
    let store = Arc::clone(&state.store);
    let stored = tokio::task::spawn_blocking(move || store.get_message(assistant_message_id)).await;
    let mut provider_id = provider_id;
    let mut endpoint = None;
    if let Ok(Ok(Message {
        provider_id: Some(provider),
        model_id: Some(model_id),
        ..
    })) = stored
    {
        provider_id = match state
            .choose_chat_provider(conversation_id, provider_id, provider, params.local_only)
            .await
        {
            Ok((id, class)) => {
                endpoint = Some(class);
                id
            }
            Err(reason) => {
                state.ask_for_provider(format!("{model_id}: {reason}"));
                return;
            }
        };
    }
    state
        .cancel_and_drain_conversation_stream(
            conversation_id,
            None,
            false,
            "superseded by continue",
        )
        .await;

    // Checkpoints only append to the row. A reply that is not saved yet has to be stored as a
    // whole first, or a crash would lose the text in between.
    let unsaved_state = Arc::clone(state);
    let saved = tokio::task::spawn_blocking(move || {
        unsaved_state.save_unsaved_reply_blocking(assistant_message_id)
    })
    .await;
    let save_error = match saved {
        Ok(Ok(_)) => None,
        Ok(Err(err)) => Some(err.to_string()),
        Err(err) => Some(err.to_string()),
    };
    if let Some(err) = save_error {
        state.notify(
            NotificationLevel::Error,
            "Continue Failed",
            format!("This reply could not be saved yet: {err}"),
        );
        return;
    }

    let (cached, stamp) = state.take_cached_tree(conversation_id);
    let store = Arc::clone(&state.store);
    let task_state = Arc::clone(state);
    let prep = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => task_state.load_tree_blocking(conversation_id)?,
        };
        reconcile_tree_in_progress_messages(&task_state, &mut tree)?;
        let message = tree.get(assistant_message_id).cloned().ok_or_else(|| {
            shale_store::StoreError::from(shale_core::CoreError::MessageNotFound(
                assistant_message_id,
            ))
        })?;
        // Later messages were written against the text as it stands, so only the
        // end of a branch may be extended in place.
        let refusal = if message.role != Role::Assistant || !message.status.can_continue() {
            Some("Only a reply that stopped early can be continued.")
        } else if !tree.children_of(Some(assistant_message_id)).is_empty() {
            Some("This reply already has messages after it. Regenerate it or send a new message.")
        } else {
            None
        };
        let model = message.provider_id.zip(message.model_id.clone());
        let (provider_kind, model_id) = match (refusal, model) {
            (None, Some(model)) => model,
            (refusal, _) => {
                let reason = refusal.unwrap_or("The model that wrote this reply is not recorded.");
                return Ok((tree, false, Err(reason)));
            }
        };

        let mut history: Vec<Message> = match message.parent_id {
            Some(parent_id) => tree.active_path(parent_id).into_iter().cloned().collect(),
            None => Vec::new(),
        };
        store.hydrate_messages(&mut history)?;
        // A compaction that finished after the click has made its summary the active
        // leaf. The reply must not grow on a branch the user cannot see, where the
        // next message would also miss it.
        let leaf_changed = tree.conversation().active_leaf != Some(assistant_message_id);
        if leaf_changed {
            tree.switch_to_branch(assistant_message_id)?;
            store.set_active_leaf(conversation_id, Some(assistant_message_id))?;
        }
        let is_marked_local =
            endpoint == Some(EndpointClass::Local) && mark_chat_as_local(&store, &mut tree)?;
        let resumed = ResumedReply::capture(&message);
        store.update_message_status(assistant_message_id, &MessageStatus::Streaming)?;
        let mut assistant_msg = message;
        assistant_msg.status = MessageStatus::Streaming;
        if let Some(slot) = tree.get_mut(assistant_message_id) {
            slot.status = MessageStatus::Streaming;
        }
        Ok::<_, shale_store::StoreError>((
            tree,
            leaf_changed || is_marked_local,
            Ok((assistant_msg, history, provider_kind, model_id, resumed)),
        ))
    })
    .await;

    let (tree, conversation_changed, outcome) = match prep {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Continue Failed",
                format!("{err}"),
            );
            return;
        }
        Err(err) => {
            tracing::error!(error = %err, "continue preparation panicked");
            return;
        }
    };
    let params = with_folder_setup(state, tree.conversation(), params).await;
    let conversation = conversation_changed.then(|| tree.conversation().clone());
    state.cache_loaded_tree_if_fresh(tree, stamp);
    let (assistant_msg, history, provider_kind, model_id, resumed) = match outcome {
        Ok(ready) => ready,
        Err(reason) => {
            state.notify(
                NotificationLevel::Warning,
                "Cannot Continue",
                reason.to_owned(),
            );
            return;
        }
    };

    if let Some(conversation) = conversation {
        state.emit(CoreEvent::ConversationUpdated { conversation });
    }
    // An empty delta switches the row back to its streaming state without
    // reloading the conversation, so the scroll position is kept.
    state.emit(CoreEvent::StreamDelta {
        conversation_id,
        message_id: assistant_message_id,
        text_delta: String::new(),
        reasoning_delta: None,
    });
    spawn_assistant_stream(
        Arc::clone(state),
        AssistantStreamParams {
            conversation_id,
            assistant_msg,
            history,
            provider_id,
            provider_kind,
            model_id,
            params,
            use_knowledge,
            tool_scope,
            resumed: Some(resumed),
        },
    );
}

#[cfg(test)]
mod tests {
    use shale_core::{ProviderKind, StopReason, ToolCallRecord};

    use super::*;

    fn reply(content: &str) -> Message {
        Message::assistant(
            ConversationId::new(),
            None,
            ProviderKind::OpenAi,
            "gpt-4.1",
            content,
            MessageStatus::EndedEarly(StopReason::OutputLimit),
        )
    }

    fn reply_with_tool_round(content: &str, round_end: usize) -> Message {
        let mut message = reply(content);
        let mut call = ToolCallRecord::pending("fs", "read", serde_json::json!({}));
        call.round_index = Some(1);
        call.round_content_start = Some(0);
        call.round_content_end = Some(round_end);
        message.tool_calls.push(call);
        message
    }

    #[test]
    fn resume_point_covers_open_text_and_skips_recorded_rounds() {
        let point = |first_round_index, open_text_start, mid_text| ResumePoint {
            first_round_index,
            open_text_start,
            mid_text,
        };
        assert_eq!(ResumePoint::of(&reply("")), point(0, 0, false));
        assert_eq!(ResumePoint::of(&reply("Half a sen")), point(0, 0, true));
        // The span of a resumed tool round must include the partial text, or
        // replaying the message to the provider would drop it.
        assert_eq!(
            ResumePoint::of(&reply_with_tool_round("Look.\n\nHalf", 5)),
            point(2, 7, true)
        );
        assert_eq!(
            ResumePoint::of(&reply_with_tool_round("Look.", 5)),
            point(2, 5, false)
        );
    }

    #[test]
    fn instruction_is_sent_only_after_unfinished_text() {
        let mut history = Vec::new();
        push_resume_context(&mut history, &reply(""), false, None);
        assert!(history.is_empty());

        push_resume_context(
            &mut history,
            &reply_with_tool_round("Look.", 5),
            false,
            None,
        );
        assert_eq!(history.len(), 1);

        history.clear();
        push_resume_context(&mut history, &reply("Half"), true, None);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content, RESUME_INSTRUCTION);

        history.clear();
        push_resume_context(
            &mut history,
            &reply_with_tool_round("Look.", 5),
            false,
            Some(3),
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content, tool_round_resume_instruction(3));
        assert!(history[1].content.contains("3 additional tool rounds"));

        assert!(tool_round_resume_instruction(1).contains("1 additional tool round."));
    }

    #[test]
    fn resumed_latency_keeps_first_ttft_and_covers_both_parts() {
        let mut message = reply("Half");
        message.usage = Some(TokenUsage {
            output_tokens: 100,
            ..TokenUsage::default()
        });
        message.latency = Some(ResponseLatency::from_metrics(200, 1_200, 100));
        let progress = TurnProgress::new(Some(ResumedReply::capture(&message)));
        let latency = progress.message_latency();
        assert_eq!(latency.ttft_ms, 200);
        assert!(latency.total_ms >= 1_200);
        assert!((latency.tokens_per_sec - 100.0).abs() < 1.0);
    }
}
