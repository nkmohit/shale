//! One streaming reply and one Arena session.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt;
use shale_core::markdown::{split_frozen_and_tail, split_markdown_blocks};
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationId, ConversationTree, CoreEvent, Message,
    MessageStatus, ModelParams, ProviderKind, ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, LlmProvider, PartStream, ProviderError,
    StreamPart, coalesce_stream,
};
use shale_store::Store;
use shale_ui::ShaleUiState;
use tokio_util::sync::CancellationToken;

use crate::mock_server::{MOCK_ARENA_MODELS, expected_response_tokens};

/// Observed terminal outcome reported by a single SSE stream or Arena column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ObservedStreamOutcome {
    /// Stream terminated cleanly with `CoalescedEvent::Finished`.
    Completed,
    /// Stream terminated via `ProviderError::Cancelled` (either during `stream_chat`
    /// setup or mid-stream).
    Cancelled,
    /// Stream closed without emitting `Finished` or `ProviderError::Cancelled`.
    Truncated,
}

pub(super) struct SingleStreamOutcome {
    pub(super) content: String,
    pub(super) reasoning: Option<String>,
    pub(super) raw_tokens: usize,
    pub(super) coalesced_flushes: usize,
    pub(super) markdown_blocks_parsed: usize,
    pub(super) usage: Option<TokenUsage>,
    pub(super) latency: Option<ResponseLatency>,
    pub(super) terminal_outcome: ObservedStreamOutcome,
}

/// One streaming reply of the soak loop.
pub(super) struct SoakStreamParams<'a> {
    pub(super) conv_id: ConversationId,
    pub(super) message_id: shale_core::MessageId,
    pub(super) model_id: &'a str,
    pub(super) max_tokens: usize,
    pub(super) coalesce_window: Duration,
    pub(super) cancel_mid_stream: bool,
}

pub(super) async fn run_single_soak_stream(
    provider: Arc<dyn LlmProvider>,
    ui_state: &mut ShaleUiState,
    params: SoakStreamParams<'_>,
) -> Result<SingleStreamOutcome> {
    let SoakStreamParams {
        conv_id,
        message_id,
        model_id,
        max_tokens,
        coalesce_window,
        cancel_mid_stream,
    } = params;
    let req_start = Instant::now();
    let prompt_msg = Message::user(
        conv_id,
        None,
        format!("Soak streaming probe for `{model_id}`"),
    );
    let params = ModelParams {
        max_tokens: Some(u32::try_from(max_tokens).unwrap_or(u32::MAX)),
        ..ModelParams::default()
    };
    let request = ChatRequest::new(model_id.to_owned(), vec![prompt_msg], params);
    let cancel = CancellationToken::new();

    let raw_stream = match provider.stream_chat(request, cancel.clone()).await {
        Ok(stream) => stream,
        Err(ProviderError::Cancelled) if cancel_mid_stream => {
            return Ok(SingleStreamOutcome {
                content: String::new(),
                reasoning: None,
                raw_tokens: 0,
                coalesced_flushes: 0,
                markdown_blocks_parsed: 0,
                usage: None,
                latency: None,
                terminal_outcome: ObservedStreamOutcome::Cancelled,
            });
        }
        Err(err) => {
            return Err(err).with_context(|| format!("soak stream_chat failed for `{model_id}`"));
        }
    };

    let raw_text_chunks = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&raw_text_chunks);
    let counted_stream: PartStream = Box::pin(raw_stream.inspect(move |item| {
        if let Ok(StreamPart::Text(text)) = item
            && !text.is_empty()
        {
            counter_clone.fetch_add(1, Ordering::Relaxed);
        }
    }));

    let coalesce_cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, model_id)
        .with_window(coalesce_window)
        .with_started_at(req_start);
    let mut coalesced = coalesce_stream(counted_stream, coalesce_cfg);

    let mut content = String::with_capacity(max_tokens * 10);
    let mut reasoning = String::new();
    let mut frozen_offset = 0usize;
    let mut markdown_blocks_parsed = 0usize;
    let mut coalesced_flushes = 0usize;
    let mut usage: Option<TokenUsage> = None;
    let mut latency: Option<ResponseLatency> = None;
    let mut terminal_outcome = ObservedStreamOutcome::Truncated;
    let mut cancelled_triggered = false;

    let drain_fut = async {
        while let Some(event_res) = coalesced.next().await {
            match event_res {
                Ok(CoalescedEvent::Delta(delta)) => {
                    coalesced_flushes += 1;
                    apply_markdown_delta(
                        &mut content,
                        &mut reasoning,
                        &delta.text,
                        delta.reasoning.as_deref(),
                        &mut frozen_offset,
                        &mut markdown_blocks_parsed,
                    );
                    ui_state.apply_core_event(CoreEvent::StreamDelta {
                        conversation_id: conv_id,
                        message_id,
                        text_delta: delta.text,
                        reasoning_delta: delta.reasoning,
                    });
                    if cancel_mid_stream && !cancelled_triggered {
                        cancelled_triggered = true;
                        cancel.cancel();
                    }
                }
                Ok(
                    CoalescedEvent::TextWasReasoning
                    | CoalescedEvent::ToolCall { .. }
                    | CoalescedEvent::Image(_)
                    | CoalescedEvent::WebResults
                    | CoalescedEvent::WebCitation(_)
                    | CoalescedEvent::ReplayState { .. },
                ) => {}
                Ok(CoalescedEvent::Usage(u)) => {
                    usage = Some(u);
                }
                Ok(CoalescedEvent::Finished(summary)) => {
                    terminal_outcome = ObservedStreamOutcome::Completed;
                    if summary.usage.is_some() {
                        usage = summary.usage;
                    }
                    latency = Some(summary.latency);
                }
                Err(ProviderError::Cancelled) if cancel_mid_stream => {
                    if terminal_outcome != ObservedStreamOutcome::Completed {
                        terminal_outcome = ObservedStreamOutcome::Cancelled;
                    }
                    break;
                }
                Err(err) => {
                    return Err(anyhow::anyhow!("unexpected soak stream error: {err}"));
                }
            }
        }
        Ok(())
    };

    tokio::time::timeout(Duration::from_secs(10), drain_fut)
        .await
        .context("soak SSE stream timed out waiting for completion/cancellation")??;

    Ok(SingleStreamOutcome {
        content,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        raw_tokens: raw_text_chunks.load(Ordering::Relaxed),
        coalesced_flushes,
        markdown_blocks_parsed,
        usage,
        latency,
        terminal_outcome,
    })
}

struct ArenaColumnOutcome {
    col_idx: usize,
    model_id: String,
    pub(super) content: String,
    pub(super) reasoning: Option<String>,
    pub(super) raw_tokens: usize,
    flushes: usize,
    md_blocks: usize,
    pub(super) usage: Option<TokenUsage>,
    pub(super) latency: Option<ResponseLatency>,
    pub(super) terminal_outcome: ObservedStreamOutcome,
}

pub(super) struct ArenaSoakOutcome {
    pub(super) session: ArenaSession,
    pub(super) total_raw_tokens: usize,
    pub(super) total_flushes: usize,
    pub(super) total_markdown_blocks: usize,
    pub(super) dropped_tokens: usize,
    pub(super) completed_columns: usize,
    pub(super) cancelled_columns: usize,
    pub(super) missed_cancellations: usize,
}

pub(super) async fn run_arena_soak_session(
    provider: Arc<dyn LlmProvider>,
    tokens_per_col: usize,
    coalesce_window: Duration,
    seed: u64,
    cancel_mid_stream: bool,
    ui_state: &mut ShaleUiState,
) -> Result<ArenaSoakOutcome> {
    let params = ModelParams {
        max_tokens: Some(u32::try_from(tokens_per_col).unwrap_or(u32::MAX)),
        ..ModelParams::default()
    };
    let columns: Vec<ArenaColumn> = MOCK_ARENA_MODELS
        .iter()
        .map(|&(id, ..)| ArenaColumn::new(ProviderKind::OpenAiCompatible, id, params.clone()))
        .collect();
    let mut session = ArenaSession::new("Soak 4-column Arena stability probe", columns)?;
    let session_id = session.id;
    ui_state.apply_core_event(CoreEvent::ArenaStarted {
        window_id: ui_state.window_id,
        session: Box::new(session.clone()),
    });

    let shared_cancel = CancellationToken::new();
    let mut tasks = Vec::with_capacity(MOCK_ARENA_MODELS.len());

    for (col_idx, &(model_id, ..)) in MOCK_ARENA_MODELS.iter().enumerate() {
        let provider_clone = Arc::clone(&provider);
        let cancel_clone = shared_cancel.clone();
        let model_owned = model_id.to_owned();
        let params_clone = params.clone();

        tasks.push(tokio::spawn(async move {
            let req_start = Instant::now();
            let user_msg = Message::user(
                ConversationId::new(),
                None,
                format!("Arena soak column {col_idx} ({model_owned})"),
            );
            let req = ChatRequest::new(model_owned.clone(), vec![user_msg], params_clone);
            let raw_stream = provider_clone.stream_chat(req, cancel_clone.clone()).await;
            let raw_stream = match raw_stream {
                Ok(s) => s,
                Err(ProviderError::Cancelled) if cancel_mid_stream => {
                    return Ok(ArenaColumnOutcome {
                        col_idx,
                        model_id: model_owned,
                        content: String::new(),
                        reasoning: None,
                        raw_tokens: 0,
                        flushes: 0,
                        md_blocks: 0,
                        usage: None,
                        latency: None,
                        terminal_outcome: ObservedStreamOutcome::Cancelled,
                    });
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Arena soak col {col_idx} stream_chat failed: {e}"
                    ));
                }
            };

            let raw_chunks = Arc::new(AtomicUsize::new(0));
            let raw_chunks_c = Arc::clone(&raw_chunks);
            let counted: PartStream = Box::pin(raw_stream.inspect(move |item| {
                if let Ok(StreamPart::Text(t)) = item
                    && !t.is_empty()
                {
                    raw_chunks_c.fetch_add(1, Ordering::Relaxed);
                }
            }));

            let cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, &model_owned)
                .with_window(coalesce_window)
                .with_started_at(req_start);
            let mut coalesced = coalesce_stream(counted, cfg);

            let mut content = String::with_capacity(tokens_per_col * 10);
            let mut reasoning = String::new();
            let mut frozen_offset = 0usize;
            let mut md_blocks = 0usize;
            let mut flushes = 0usize;
            let mut usage: Option<TokenUsage> = None;
            let mut latency: Option<ResponseLatency> = None;
            let mut terminal_outcome = ObservedStreamOutcome::Truncated;

            while let Some(ev_res) = coalesced.next().await {
                match ev_res {
                    Ok(CoalescedEvent::Delta(d)) => {
                        flushes += 1;
                        apply_markdown_delta(
                            &mut content,
                            &mut reasoning,
                            &d.text,
                            d.reasoning.as_deref(),
                            &mut frozen_offset,
                            &mut md_blocks,
                        );
                        if cancel_mid_stream {
                            cancel_clone.cancel();
                        }
                    }
                    Ok(
                        CoalescedEvent::TextWasReasoning
                        | CoalescedEvent::ToolCall { .. }
                        | CoalescedEvent::Image(_)
                        | CoalescedEvent::WebResults
                        | CoalescedEvent::WebCitation(_)
                        | CoalescedEvent::ReplayState { .. },
                    ) => {}
                    Ok(CoalescedEvent::Usage(u)) => usage = Some(u),
                    Ok(CoalescedEvent::Finished(s)) => {
                        terminal_outcome = ObservedStreamOutcome::Completed;
                        if s.usage.is_some() {
                            usage = s.usage;
                        }
                        latency = Some(s.latency);
                    }
                    Err(ProviderError::Cancelled) if cancel_mid_stream => {
                        if terminal_outcome != ObservedStreamOutcome::Completed {
                            terminal_outcome = ObservedStreamOutcome::Cancelled;
                        }
                        break;
                    }
                    Err(e) => {
                        return Err(anyhow::anyhow!("Arena soak col {col_idx} error: {e}"));
                    }
                }
            }

            Ok(ArenaColumnOutcome {
                col_idx,
                model_id: model_owned,
                content,
                reasoning: (!reasoning.is_empty()).then_some(reasoning),
                raw_tokens: raw_chunks.load(Ordering::Relaxed),
                flushes,
                md_blocks,
                usage,
                latency,
                terminal_outcome,
            })
        }));
    }

    let mut total_raw_tokens = 0usize;
    let mut total_flushes = 0usize;
    let mut total_markdown_blocks = 0usize;
    let mut dropped_tokens = 0usize;
    let mut completed_columns = 0usize;
    let mut cancelled_columns = 0usize;
    let mut missed_cancellations = 0usize;

    for task in tasks {
        let col_outcome = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .context("Arena soak column task timed out")?
            .context("Arena soak column task panicked")??;

        total_raw_tokens += col_outcome.raw_tokens;
        total_flushes += col_outcome.flushes;
        total_markdown_blocks += col_outcome.md_blocks;

        let status = match col_outcome.terminal_outcome {
            ObservedStreamOutcome::Cancelled => {
                cancelled_columns += 1;
                MessageStatus::Cancelled
            }
            ObservedStreamOutcome::Completed => {
                completed_columns += 1;
                if cancel_mid_stream {
                    // Required cancellation was ignored and the column completed normally.
                    missed_cancellations += 1;
                } else {
                    let expected: String =
                        expected_response_tokens(&col_outcome.model_id, tokens_per_col, seed)
                            .concat();
                    if col_outcome.raw_tokens < tokens_per_col {
                        dropped_tokens += tokens_per_col - col_outcome.raw_tokens;
                    }
                    if col_outcome.content != expected {
                        dropped_tokens += 1;
                    }
                }
                MessageStatus::Complete
            }
            ObservedStreamOutcome::Truncated => {
                if cancel_mid_stream {
                    missed_cancellations += 1;
                } else {
                    dropped_tokens += 1;
                }
                MessageStatus::Error(
                    "Arena soak column stream ended without Finished or Cancelled terminal event"
                        .to_owned(),
                )
            }
        };

        let col_idx = col_outcome.col_idx;
        if !col_outcome.content.is_empty() || col_outcome.reasoning.is_some() {
            session.append_delta(
                col_idx,
                &col_outcome.content,
                col_outcome.reasoning.as_deref(),
            )?;
            ui_state.apply_core_event(CoreEvent::ArenaDelta {
                session_id,
                column_index: col_idx,
                text_delta: col_outcome.content,
                reasoning_delta: col_outcome.reasoning,
            });
        }
        if let Some(col) = session.columns.get_mut(col_idx) {
            col.status = status.clone();
            col.usage = col_outcome.usage;
            col.latency = col_outcome.latency;
        }
        ui_state.apply_core_event(CoreEvent::ArenaColumnFinished {
            session_id,
            column_index: col_idx,
            usage: col_outcome.usage,
            latency: col_outcome.latency,
            cost_usd: None,
            pricing: None,
            status,
            error_kind: None,
        });
        // Read cached Arc<str> snapshots to exercise ArenaTextCache reuse & invalidation.
        let _ = ui_state.arena_column_content_shared(col_idx);
    }

    Ok(ArenaSoakOutcome {
        session,
        total_raw_tokens,
        total_flushes,
        total_markdown_blocks,
        dropped_tokens,
        completed_columns,
        cancelled_columns,
        missed_cancellations,
    })
}

fn apply_markdown_delta(
    committed_content: &mut String,
    committed_reasoning: &mut String,
    text_delta: &str,
    reasoning_delta: Option<&str>,
    frozen_byte_offset: &mut usize,
    markdown_blocks_parsed: &mut usize,
) {
    if let Some(reasoning) = reasoning_delta {
        committed_reasoning.push_str(reasoning);
    }
    if !text_delta.is_empty() {
        committed_content.push_str(text_delta);
        let active_slice = committed_content.get(*frozen_byte_offset..).unwrap_or("");
        let (rel_frozen, active_tail) = split_frozen_and_tail(active_slice);
        if rel_frozen > 0 {
            let newly_frozen = active_slice.get(..rel_frozen).unwrap_or("");
            let frozen_blocks = split_markdown_blocks(newly_frozen);
            *markdown_blocks_parsed += frozen_blocks.len();
            *frozen_byte_offset += rel_frozen;
            std::hint::black_box(&frozen_blocks);
        }
        let tail_blocks = split_markdown_blocks(active_tail);
        *markdown_blocks_parsed += tail_blocks.len();
        std::hint::black_box(&tail_blocks);
    }
}

pub(super) fn create_seeded_branching_conversation(
    store: &Store,
    index: usize,
) -> Result<ConversationId> {
    let mut conv = Conversation::new(format!("Soak Thread #{index:04}"));
    let conv_id = conv.id;

    let u1 = Message::user(
        conv_id,
        None,
        format!("Seed prompt #{index}: describe SQLite WAL checkpoint truncation and FTS5 search."),
    );
    let a1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[0].0,
        "SQLite WAL mode keeps concurrent readers non-blocking and reclaims frames via TRUNCATE checkpoints.",
        MessageStatus::Complete,
    );
    let a1_alt = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::OpenAiCompatible,
        MOCK_ARENA_MODELS[1].0,
        "Alternate branch: FTS5 porter unicode61 indexes update atomically inside WAL transactions.",
        MessageStatus::Complete,
    );
    conv.active_leaf = Some(a1.id);

    let tree = ConversationTree::from_messages(conv, vec![u1, a1, a1_alt])
        .context("failed to construct seeded soak ConversationTree")?;
    store.save_tree(&tree)?;
    Ok(conv_id)
}
