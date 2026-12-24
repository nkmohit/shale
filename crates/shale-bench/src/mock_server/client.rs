//! Reads several streams at the same time and measures them.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use shale_core::markdown::{split_frozen_and_tail, split_markdown_blocks};
use shale_core::{
    ConversationId, Message, ModelParams, ProviderConfig, ProviderId, ProviderKind,
    ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, LlmProvider, OpenAiProvider, PartStream,
    StreamPart, coalesce_stream,
};
use tokio_util::sync::CancellationToken;

use crate::stats::SummaryStats;

use super::chat::expected_response_tokens;

// ============================================================================
// Byte-Safe Incremental SSE Parser & Real `shale-providers` Arena Consumer
// ============================================================================

/// Byte-level incremental Server-Sent Events parser.
///
/// Buffers raw network bytes until line breaks (`\n`, `\r\n`) before UTF-8 decoding
/// so multi-byte characters split across arbitrary TCP chunks never corrupt.
#[derive(Debug, Default)]
pub struct IncrementalSseParser {
    line_buf: Vec<u8>,
    event_data_lines: Vec<String>,
    checked_bom: bool,
}

impl IncrementalSseParser {
    /// Creates a new empty SSE parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds raw bytes from an HTTP body chunk and returns zero or more complete SSE `data` payloads.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        let mut dispatched = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                self.process_complete_line(&mut dispatched)?;
            } else {
                self.line_buf.push(byte);
            }
        }
        Ok(dispatched)
    }

    /// Flushes any trailing line/event at stream EOF.
    pub fn finish_eof(&mut self) -> Result<Vec<String>> {
        let mut dispatched = Vec::new();
        if !self.line_buf.is_empty() {
            self.process_complete_line(&mut dispatched)?;
        }
        if !self.event_data_lines.is_empty() {
            dispatched.push(self.event_data_lines.join("\n"));
            self.event_data_lines.clear();
        }
        Ok(dispatched)
    }

    fn process_complete_line(&mut self, dispatched: &mut Vec<String>) -> Result<()> {
        if self.line_buf.last() == Some(&b'\r') {
            self.line_buf.pop();
        }
        if !self.checked_bom {
            self.checked_bom = true;
            if self.line_buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
                self.line_buf.drain(..3);
            }
        }

        let line = std::str::from_utf8(&self.line_buf)
            .context("invalid UTF-8 sequence in complete SSE line")?
            .to_owned();
        self.line_buf.clear();

        if line.is_empty() {
            if !self.event_data_lines.is_empty() {
                dispatched.push(self.event_data_lines.join("\n"));
                self.event_data_lines.clear();
            }
            return Ok(());
        }

        if line.starts_with(':') {
            // SSE comment / heartbeat frame.
            return Ok(());
        }

        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            self.event_data_lines.push(value.to_owned());
        }

        Ok(())
    }
}

/// Telemetry collected for a single streamed Arena column through `shale-providers` + `shale-core::markdown`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaColumnStreamResult {
    pub column_index: usize,
    pub model_id: String,
    pub content: String,
    pub reasoning_content: Option<String>,
    pub token_chunks_received: usize,
    pub coalesced_flushes: usize,
    pub markdown_blocks_parsed: usize,
    pub tool_calls_received: usize,
    pub saw_done_sentinel: bool,
    pub usage: Option<TokenUsage>,
    pub latency: ResponseLatency,
    pub flush_cpu_samples_ms: Vec<f64>,
}

/// Aggregated telemetry across a 4-way parallel Arena streaming run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaThroughputReport {
    pub columns: Vec<ArenaColumnStreamResult>,
    pub total_tokens_received: usize,
    pub expected_total_tokens: usize,
    pub dropped_tokens: usize,
    pub exact_content_match: bool,
    pub wall_time_ms: f64,
    pub aggregate_tokens_per_sec: f64,
    pub flush_cpu_stats_ms: SummaryStats,
    pub total_flushes: usize,
    pub total_markdown_blocks_parsed: usize,
}

/// Streams `models.len()` (default 4) concurrent OpenAI SSE completions from `base_url_v1`
/// through `shale-providers`' real [`OpenAiProvider`], [`coalesce_stream`] (8 ms window),
/// and incremental Markdown block splitting ([`split_frozen_and_tail`] + [`split_markdown_blocks`]).
pub async fn consume_arena_streams(
    base_url_v1: &str,
    models: &[&str],
    expected_tokens_per_col: usize,
    coalesce_window: Duration,
    seed: u64,
) -> Result<ArenaThroughputReport> {
    if models.is_empty() {
        bail!("consume_arena_streams requires at least one model");
    }

    let provider_cfg = ProviderConfig {
        id: ProviderId::new(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: "Shale Bench Mock".to_owned(),
        base_url: base_url_v1.trim_end_matches('/').to_owned(),
        enabled: true,
        keychain_account: String::new(),
    };
    let provider = Arc::new(
        OpenAiProvider::new(&provider_cfg, None)
            .context("failed to build OpenAiProvider for Arena streaming benchmark")?,
    );

    let suite_start = Instant::now();

    let mut tasks = Vec::with_capacity(models.len());
    for (col_idx, &model_name) in models.iter().enumerate() {
        let provider_clone = Arc::clone(&provider);
        let model_owned = model_name.to_owned();
        tasks.push(tokio::spawn(async move {
            consume_single_column(
                provider_clone,
                col_idx,
                model_owned,
                expected_tokens_per_col,
                coalesce_window,
            )
            .await
        }));
    }

    let mut columns = Vec::with_capacity(tasks.len());
    for task in tasks {
        let col = task.await.context("Arena column task panicked")??;
        columns.push(col);
    }
    columns.sort_by_key(|c| c.column_index);

    let wall_elapsed = suite_start.elapsed();
    let wall_time_ms = wall_elapsed.as_secs_f64() * 1_000.0;

    let expected_total_tokens = models.len() * expected_tokens_per_col;
    let total_tokens_received: usize = columns.iter().map(|c| c.token_chunks_received).sum();
    let dropped_tokens = expected_total_tokens.saturating_sub(total_tokens_received);

    let mut exact_content_match = total_tokens_received == expected_total_tokens;
    for col in &columns {
        let expected_text: String =
            expected_response_tokens(&col.model_id, expected_tokens_per_col, seed).concat();
        if col.content != expected_text || !col.saw_done_sentinel {
            exact_content_match = false;
        }
    }

    let mut all_flush_samples = Vec::new();
    let mut total_flushes = 0usize;
    let mut total_markdown_blocks_parsed = 0usize;
    for col in &columns {
        total_flushes += col.coalesced_flushes;
        total_markdown_blocks_parsed += col.markdown_blocks_parsed;
        all_flush_samples.extend_from_slice(&col.flush_cpu_samples_ms);
    }

    // Compute aggregate generation throughput across all parallel columns after average TTFT.
    let avg_ttft_ms = columns
        .iter()
        .map(|c| c.latency.ttft_ms as f64)
        .sum::<f64>()
        / (columns.len() as f64);
    let gen_window_secs = ((wall_time_ms - avg_ttft_ms).max(1.0)) / 1_000.0;
    let aggregate_tokens_per_sec = (total_tokens_received as f64) / gen_window_secs;

    Ok(ArenaThroughputReport {
        columns,
        total_tokens_received,
        expected_total_tokens,
        dropped_tokens,
        exact_content_match,
        wall_time_ms,
        aggregate_tokens_per_sec,
        flush_cpu_stats_ms: SummaryStats::from_samples(&all_flush_samples),
        total_flushes,
        total_markdown_blocks_parsed,
    })
}

async fn consume_single_column(
    provider: Arc<OpenAiProvider>,
    column_index: usize,
    model_id: String,
    max_tokens: usize,
    coalesce_window: Duration,
) -> Result<ArenaColumnStreamResult> {
    let req_start = Instant::now();
    let conv_id = ConversationId::new();
    let user_msg = Message::user(
        conv_id,
        None,
        format!("Run Arena streaming benchmark for column {column_index}"),
    );
    let params = ModelParams {
        max_tokens: Some(u32::try_from(max_tokens).unwrap_or(u32::MAX)),
        ..ModelParams::default()
    };
    let request = ChatRequest::new(model_id.clone(), vec![user_msg], params);
    let cancel = CancellationToken::new();

    let raw_stream = provider
        .stream_chat(request, cancel)
        .await
        .with_context(|| format!("Arena column {column_index} provider stream_chat failed"))?;

    let raw_text_chunks = Arc::new(AtomicUsize::new(0));
    let raw_text_chunks_counter = Arc::clone(&raw_text_chunks);
    let counted_stream: PartStream = Box::pin(raw_stream.inspect(move |item| {
        if let Ok(StreamPart::Text(text)) = item
            && !text.is_empty()
        {
            raw_text_chunks_counter.fetch_add(1, Ordering::Relaxed);
        }
    }));

    let coalesce_cfg = CoalesceConfig::new(ProviderKind::OpenAiCompatible, &model_id)
        .with_window(coalesce_window)
        .with_started_at(req_start);
    let mut coalesced = coalesce_stream(counted_stream, coalesce_cfg);

    let mut committed_content = String::with_capacity(max_tokens * 12);
    let mut committed_reasoning = String::new();
    let mut frozen_byte_offset = 0usize;
    let mut markdown_blocks_parsed = 0usize;
    let mut coalesced_flushes = 0usize;
    let mut tool_calls_received = 0usize;
    let mut flush_cpu_samples_ms = Vec::new();
    let mut usage: Option<TokenUsage> = None;
    let mut summary_latency: Option<ResponseLatency> = None;
    let mut saw_done_sentinel = false;

    while let Some(event_res) = coalesced.next().await {
        let event = event_res.with_context(|| {
            format!("Arena column {column_index} encountered provider stream error")
        })?;
        match event {
            CoalescedEvent::Delta(delta) => {
                let cpu_ms = apply_coalesced_markdown_flush(
                    &mut committed_content,
                    &mut committed_reasoning,
                    &delta.text,
                    delta.reasoning.as_deref(),
                    &mut frozen_byte_offset,
                    &mut markdown_blocks_parsed,
                );
                coalesced_flushes += 1;
                flush_cpu_samples_ms.push(cpu_ms);
            }
            // The benchmark server sends no think tags.
            CoalescedEvent::TextWasReasoning => {}
            CoalescedEvent::ToolCall { .. } => {
                tool_calls_received += 1;
            }
            CoalescedEvent::Image(_)
            | CoalescedEvent::WebResults
            | CoalescedEvent::WebCitation(_)
            | CoalescedEvent::ReplayState { .. } => {}
            CoalescedEvent::Usage(u) => {
                usage = Some(u);
            }
            CoalescedEvent::Finished(summary) => {
                saw_done_sentinel = true;
                if summary.usage.is_some() {
                    usage = summary.usage;
                }
                summary_latency = Some(summary.latency);
            }
        }
    }

    let token_chunks_received = raw_text_chunks.load(Ordering::Relaxed);
    let latency = summary_latency.unwrap_or_else(|| {
        let total_ms = req_start.elapsed().as_millis() as u64;
        let out_tokens = usage
            .map(|u| u.output_tokens)
            .unwrap_or(token_chunks_received as u64);
        ResponseLatency::from_metrics(total_ms, total_ms, out_tokens)
    });

    Ok(ArenaColumnStreamResult {
        column_index,
        model_id,
        content: committed_content,
        reasoning_content: (!committed_reasoning.is_empty()).then_some(committed_reasoning),
        token_chunks_received,
        coalesced_flushes,
        markdown_blocks_parsed,
        tool_calls_received,
        saw_done_sentinel,
        usage,
        latency,
        flush_cpu_samples_ms,
    })
}

/// Applies one coalesced `shale-providers` delta batch to the column buffer and runs
/// `shale_core::markdown`'s incremental frozen-prefix + active-tail Markdown block splitter,
/// returning CPU elapsed time in milliseconds.
fn apply_coalesced_markdown_flush(
    committed_content: &mut String,
    committed_reasoning: &mut String,
    text_delta: &str,
    reasoning_delta: Option<&str>,
    frozen_byte_offset: &mut usize,
    markdown_blocks_parsed: &mut usize,
) -> f64 {
    let t0 = Instant::now();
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
    std::hint::black_box(committed_content.len());
    t0.elapsed().as_secs_f64() * 1_000.0
}
