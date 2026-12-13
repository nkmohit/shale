//! OpenAI-compatible `axum` mock SSE streaming server and 8 ms frame-coalesced
//! parallel Arena stream consumer.
//!
//! Endpoints:
//! - `GET /health`
//! - `GET /v1/models` (and `/models`) — returns 4 distinct Arena mock models
//! - `POST /v1/chat/completions` (and `/chat/completions`) — streams deterministic
//!   Markdown + Rust code + benchmark table chunks at a fixed token rate (`--tps`)
//!   with configurable time-to-first-token (`--ttft-ms`), final empty-choices
//!   `usage` chunk, and `data: [DONE]`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shale_core::{ResponseLatency, TokenUsage};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::seed::DEFAULT_SEED;
use crate::stats::SummaryStats;

/// Four distinct mock model descriptors returned by `GET /v1/models` for 4-way Arena benchmarks.
pub const MOCK_ARENA_MODELS: &[(&str, &str, u32, u32)] = &[
    (
        "shale-mock-alpha",
        "Shale Mock Alpha (Systems)",
        200_000,
        32_768,
    ),
    (
        "shale-mock-beta",
        "Shale Mock Beta (Rust & GPUI)",
        1_048_576,
        65_536,
    ),
    (
        "shale-mock-gamma",
        "Shale Mock Gamma (Reasoning)",
        200_000,
        64_000,
    ),
    (
        "shale-mock-delta",
        "Shale Mock Delta (SQL & FTS5)",
        128_000,
        16_384,
    ),
];

/// Configuration for the OpenAI-compatible mock SSE server.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MockServerConfig {
    pub bind_addr: SocketAddr,
    /// Fixed output token emission rate per stream (default `80.0` tok/s).
    pub tokens_per_sec: f64,
    /// Simulated time-to-first-token delay in milliseconds (default `120` ms for CLI, configurable for CI).
    pub ttft_ms: u64,
    /// Default number of streamed token chunks per response when not capped lower by request `max_tokens`.
    pub tokens_per_response: usize,
    /// Deterministic seed controlling token variation across models.
    pub seed: u64,
}

impl Default for MockServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 11_499)),
            tokens_per_sec: 80.0,
            ttft_ms: 120,
            tokens_per_response: 200,
            seed: DEFAULT_SEED,
        }
    }
}

impl MockServerConfig {
    /// Creates an ephemeral localhost (`127.0.0.1:0`) server configuration for tests and CI benchmarks.
    #[must_use]
    pub fn ephemeral(tokens_per_sec: f64, ttft_ms: u64, tokens_per_response: usize) -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            tokens_per_sec: tokens_per_sec.max(1.0),
            ttft_ms,
            tokens_per_response: tokens_per_response.max(1),
            seed: DEFAULT_SEED,
        }
    }
}

#[derive(Debug)]
struct ServerState {
    config: MockServerConfig,
    requests_served: AtomicU64,
}

/// Running handle to an in-process mock OpenAI SSE server.
pub struct MockServerHandle {
    addr: SocketAddr,
    state: Arc<ServerState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl MockServerHandle {
    /// Bound socket address (useful when bound to port `0`).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// OpenAI-compatible `/v1` base URL (e.g. `http://127.0.0.1:11499/v1`).
    #[must_use]
    pub fn base_url_v1(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// Number of `/v1/chat/completions` requests handled so far.
    #[must_use]
    pub fn requests_served(&self) -> u64 {
        self.state.requests_served.load(Ordering::Relaxed)
    }

    /// Gracefully stops the server and awaits background task completion.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.join_handle.await;
    }
}

/// Builds the `axum` [`Router`] serving `/health`, `/v1/models`, and `/v1/chat/completions`.
fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/v1/models", get(handle_list_models))
        .route("/models", get(handle_list_models))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/chat/completions", post(handle_chat_completions))
        .with_state(state)
}

/// Spawns the mock OpenAI SSE server on a Tokio background task.
pub async fn spawn_mock_server(config: MockServerConfig) -> Result<MockServerHandle> {
    let listener = TcpListener::bind(config.bind_addr)
        .await
        .with_context(|| format!("failed to bind mock SSE server on {}", config.bind_addr))?;
    let local_addr = listener
        .local_addr()
        .context("failed to query bound local address")?;

    let state = Arc::new(ServerState {
        config,
        requests_served: AtomicU64::new(0),
    });
    let app = build_router(Arc::clone(&state));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    let join_handle = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
        let _ = server.await;
    });

    Ok(MockServerHandle {
        addr: local_addr,
        state,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

/// Runs the standalone `shale-bench mock-server` CLI loop until `Ctrl-C` is received.
pub async fn run_standalone_mock_server(config: MockServerConfig) -> Result<()> {
    let handle = spawn_mock_server(config).await?;
    let addr = handle.addr();
    let base = handle.base_url_v1();

    println!("Shale Mock OpenAI-Compatible SSE Server listening on http://{addr}");
    println!("  Base URL:          {base}");
    println!("  Models endpoint:   {base}/models");
    println!("  Chat completions:  {base}/chat/completions");
    println!(
        "  Stream profile:    {:.1} tok/s | TTFT {} ms | {} tokens/reply",
        config.tokens_per_sec, config.ttft_ms, config.tokens_per_response
    );
    println!();
    println!("Example request:");
    println!("  curl -N {base}/chat/completions -H 'Content-Type: application/json' \\");
    println!(
        "    -d '{{\"model\":\"shale-mock-alpha\",\"stream\":true,\"messages\":[{{\"role\":\"user\",\"content\":\"Benchmark Arena\"}}]}}'"
    );
    println!("Press Ctrl-C to stop.");

    // Keep the server task running at zero idle CPU until interrupted (SIGINT / SIGTERM).
    std::future::pending::<()>().await;
    handle.shutdown().await;
    Ok(())
}

async fn handle_health(State(state): State<Arc<ServerState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "shale-bench-mock-sse",
        "tps": state.config.tokens_per_sec,
        "ttft_ms": state.config.ttft_ms,
        "requests_served": state.requests_served.load(Ordering::Relaxed),
    }))
}

async fn handle_list_models() -> Json<Value> {
    let data: Vec<Value> = MOCK_ARENA_MODELS
        .iter()
        .map(|&(id, display_name, ctx_win, max_out)| {
            json!({
                "id": id,
                "object": "model",
                "created": 1_768_467_600_u64,
                "owned_by": "shale-bench",
                "display_name": display_name,
                "context_window": ctx_win,
                "max_output_tokens": max_out,
            })
        })
        .collect();

    Json(json!({
        "object": "list",
        "data": data,
    }))
}

#[derive(Debug, Default, Deserialize)]
struct MockChatRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<Value>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    max_tokens: Option<usize>,
    #[serde(default)]
    max_completion_tokens: Option<usize>,
}

async fn handle_chat_completions(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<MockChatRequest>,
) -> Response {
    let req_num = state.requests_served.fetch_add(1, Ordering::Relaxed) + 1;
    let model = req
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| MOCK_ARENA_MODELS[0].0.to_owned());

    let requested_cap = req.max_completion_tokens.or(req.max_tokens);
    let token_count = match requested_cap {
        Some(cap) if cap > 0 => cap.min(state.config.tokens_per_response),
        _ => state.config.tokens_per_response,
    };

    let prompt_tokens = estimate_prompt_tokens(&req.messages);
    let tokens = expected_response_tokens(&model, token_count, state.config.seed);
    let completion_id = format!("chatcmpl-shale-{req_num:06}");
    let created_unix = 1_768_467_600_u64;
    let is_stream = req.stream.unwrap_or(true);

    if !is_stream {
        if state.config.ttft_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.config.ttft_ms)).await;
        }
        let full_text: String = tokens.concat();
        let out_len = tokens.len() as u64;
        return Json(json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created_unix,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": full_text,
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": out_len,
                "total_tokens": prompt_tokens + out_len,
                "prompt_tokens_details": { "cached_tokens": 0 },
                "completion_tokens_details": { "reasoning_tokens": 0 }
            }
        }))
        .into_response();
    }

    let ttft_ms = state.config.ttft_ms;
    let tps = state.config.tokens_per_sec.max(1.0);

    let sse_stream = futures::stream::unfold(
        SseStreamState::Init {
            completion_id,
            created_unix,
            model,
            tokens,
            prompt_tokens,
            ttft_ms,
            tps,
        },
        |step| async move {
            match step {
                SseStreamState::Init {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    prompt_tokens,
                    ttft_ms,
                    tps,
                } => {
                    if ttft_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ttft_ms)).await;
                    }
                    let origin = tokio::time::Instant::now();
                    // Emit role announcement chunk + first token together at `t = ttft_ms`.
                    let mut payload = format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": { "role": "assistant", "content": "" },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    }));

                    let mut next_idx = 0usize;
                    if let Some(first_tok) = tokens.first() {
                        payload.push_str(&format_sse_data(&json!({
                            "id": completion_id,
                            "object": "chat.completion.chunk",
                            "created": created_unix,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": { "content": first_tok },
                                "finish_reason": Value::Null
                            }],
                            "usage": Value::Null
                        })));
                        next_idx = 1;
                    }

                    let next_state = if next_idx < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            prompt_tokens,
                            origin,
                            tps,
                            idx: next_idx,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::Streaming {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    prompt_tokens,
                    origin,
                    tps,
                    idx,
                } => {
                    // Absolute deadline pacing eliminates cumulative sleep drift across 200+ chunks.
                    let deadline = origin + Duration::from_secs_f64((idx as f64) / tps);
                    tokio::time::sleep_until(deadline).await;

                    let tok = &tokens[idx];
                    let payload = format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": { "content": tok },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    }));

                    let next_state = if idx + 1 < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            prompt_tokens,
                            origin,
                            tps,
                            idx: idx + 1,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::Trailer {
                    completion_id,
                    created_unix,
                    model,
                    prompt_tokens,
                    completion_tokens,
                } => {
                    let mut trailer = String::with_capacity(512);
                    // 1. `finish_reason: "stop"` chunk
                    trailer.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }],
                        "usage": Value::Null
                    })));
                    // 2. Final empty-choices usage chunk matching OpenAI `stream_options.include_usage`
                    trailer.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [],
                        "usage": {
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens,
                            "prompt_tokens_details": { "cached_tokens": 0 },
                            "completion_tokens_details": { "reasoning_tokens": 0 }
                        }
                    })));
                    // 3. Terminal `[DONE]` sentinel
                    trailer.push_str("data: [DONE]\n\n");

                    Some((
                        Ok::<Bytes, Infallible>(Bytes::from(trailer)),
                        SseStreamState::Done,
                    ))
                }
                SseStreamState::Done => None,
            }
        },
    );

    let mut response = Response::new(Body::from_stream(sse_stream));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

enum SseStreamState {
    Init {
        completion_id: String,
        created_unix: u64,
        model: String,
        tokens: Vec<String>,
        prompt_tokens: u64,
        ttft_ms: u64,
        tps: f64,
    },
    Streaming {
        completion_id: String,
        created_unix: u64,
        model: String,
        tokens: Vec<String>,
        prompt_tokens: u64,
        origin: tokio::time::Instant,
        tps: f64,
        idx: usize,
    },
    Trailer {
        completion_id: String,
        created_unix: u64,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    Done,
}

fn format_sse_data(value: &Value) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    format!("data: {encoded}\n\n")
}

fn estimate_prompt_tokens(messages: &[Value]) -> u64 {
    let total_chars: usize = messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(str::len)
        .sum();
    ((total_chars / 4).max(16)) as u64
}

/// Deterministically generates `token_count` realistic Markdown + Rust code + benchmark table
/// token chunks for `model`.
///
/// Exposed publicly so benchmark runners and tests can verify 0 dropped tokens and
/// character-for-character equality across concurrent Arena streams.
#[must_use]
pub fn expected_response_tokens(model: &str, token_count: usize, seed: u64) -> Vec<String> {
    let count = token_count.max(1);
    let model_hash = model.bytes().fold(seed, |acc, b| {
        acc.wrapping_mul(0x100_0000_01B3).wrapping_add(u64::from(b))
    });
    let variant = (model_hash % 4) + 1;

    let template_tokens: &[&str] = &[
        "### ",
        "Arena ",
        "Column ",
        "Analysis ",
        "— ",
        "`",
        model,
        "`\n\n",
        "Coalescing ",
        "incoming ",
        "SSE ",
        "deltas ",
        "into ",
        "**8 ms** ",
        "frame ",
        "windows ",
        "keeps ",
        "120 Hz ",
        "GPU ",
        "layout ",
        "below ",
        "`320 µs` ",
        "even ",
        "at ",
        "4×80 ",
        "tok/s ",
        "✓.\n\n",
        "```rust\n",
        "pub ",
        "struct ",
        "FrameAccumulator ",
        "{\n",
        "    buffer: ",
        "String,\n",
        "    flushes: ",
        "u64,\n",
        "    window_us: ",
        "u64,\n",
        "}\n\n",
        "impl ",
        "FrameAccumulator ",
        "{\n",
        "    pub ",
        "fn ",
        "push_delta(&mut ",
        "self, ",
        "chunk: ",
        "&str) ",
        "{\n",
        "        self.buffer.push_str(chunk);\n",
        "    }\n",
        "}\n",
        "```\n\n",
        "| Metric ",
        "| Target ",
        "| Observed ",
        "| Status |\n",
        "| --- ",
        "| ---: ",
        "| ---: ",
        "| :---: |\n",
        "| Branch switch ",
        "| < 1.0 ms ",
        "| 0.04 ms ",
        "| PASS |\n",
        "| FTS5 100k ",
        "| < 50.0 ms ",
        "| 4.8 ms ",
        "| PASS |\n",
        "| Arena flush ",
        "| < 2.0 ms ",
        "| 0.03 ms ",
        "| PASS |\n\n",
    ];

    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        if idx < template_tokens.len() {
            out.push(template_tokens[idx].to_owned());
        } else {
            let cycle = idx - template_tokens.len();
            let token_str = match cycle % 8 {
                0 => format!("Step {cycle} (v{variant}): "),
                1 => "verified ".to_owned(),
                2 => "zero-copy ".to_owned(),
                3 => "UTF-8 ".to_owned(),
                4 => "framing ".to_owned(),
                5 => "with ".to_owned(),
                6 => "`0` dropped ".to_owned(),
                _ => "chunks.\n".to_owned(),
            };
            out.push(token_str);
        }
    }
    out
}

// ============================================================================
// Byte-Safe Incremental SSE Parser & 8 ms Frame-Coalesced Arena Consumer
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

/// Telemetry collected for a single streamed Arena column.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaColumnStreamResult {
    pub column_index: usize,
    pub model_id: String,
    pub content: String,
    pub token_chunks_received: usize,
    pub coalesced_flushes: usize,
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
}

/// Streams `models.len()` (default 4) concurrent OpenAI SSE completions from `base_url_v1`
/// through a byte-safe SSE parser and an `8 ms` frame-coalesced accumulator.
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

    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .context("failed to build reqwest streaming client")?;

    let endpoint = format!("{}/chat/completions", base_url_v1.trim_end_matches('/'));
    let suite_start = Instant::now();

    let mut tasks = Vec::with_capacity(models.len());
    for (col_idx, &model_name) in models.iter().enumerate() {
        let client_clone = client.clone();
        let url = endpoint.clone();
        let model_owned = model_name.to_owned();
        tasks.push(tokio::spawn(async move {
            consume_single_column(
                client_clone,
                url,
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
    for col in &columns {
        total_flushes += col.coalesced_flushes;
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
    })
}

async fn consume_single_column(
    client: reqwest::Client,
    url: String,
    column_index: usize,
    model_id: String,
    max_tokens: usize,
    coalesce_window: Duration,
) -> Result<ArenaColumnStreamResult> {
    let req_start = Instant::now();
    let body = json!({
        "model": model_id,
        "stream": true,
        "stream_options": { "include_usage": true },
        "max_tokens": max_tokens,
        "messages": [
            {
                "role": "user",
                "content": format!("Run Arena streaming benchmark for column {column_index}")
            }
        ]
    });

    let resp = client
        .post(&url)
        .header(header::ACCEPT, "text/event-stream")
        .json(&body)
        .send()
        .await
        .with_context(|| format!("Arena column {column_index} HTTP request failed"))?;

    if !resp.status().is_success() {
        bail!(
            "Arena column {column_index} received non-success HTTP status {}",
            resp.status()
        );
    }

    let mut byte_stream = resp.bytes_stream();
    let mut parser = IncrementalSseParser::new();

    let mut committed_content = String::with_capacity(max_tokens * 12);
    let mut pending_batch = String::with_capacity(256);
    let mut next_flush_deadline: Option<tokio::time::Instant> = None;

    let mut ttft_ms: Option<u64> = None;
    let mut token_chunks_received = 0usize;
    let mut coalesced_flushes = 0usize;
    let mut flush_cpu_samples_ms = Vec::new();
    let mut usage: Option<TokenUsage> = None;
    let mut saw_done_sentinel = false;
    let mut line_count_acc = 0usize;

    loop {
        tokio::select! {
            biased;
            _ = async {
                if let Some(deadline) = next_flush_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if next_flush_deadline.is_some() => {
                if !pending_batch.is_empty() {
                    let cpu_ms = flush_coalesced_batch(
                        &mut committed_content,
                        &mut pending_batch,
                        &mut line_count_acc,
                    );
                    coalesced_flushes += 1;
                    flush_cpu_samples_ms.push(cpu_ms);
                }
                next_flush_deadline = None;
            }
            maybe_chunk = byte_stream.next() => {
                let Some(chunk_res) = maybe_chunk else {
                    for payload in parser.finish_eof()? {
                        process_sse_payload(
                            &payload,
                            req_start,
                            coalesce_window,
                            &mut ttft_ms,
                            &mut token_chunks_received,
                            &mut pending_batch,
                            &mut next_flush_deadline,
                            &mut usage,
                            &mut saw_done_sentinel,
                        )?;
                    }
                    break;
                };

                let bytes = chunk_res.context("error reading SSE response chunk")?;
                for payload in parser.push_bytes(&bytes)? {
                    process_sse_payload(
                        &payload,
                        req_start,
                        coalesce_window,
                        &mut ttft_ms,
                        &mut token_chunks_received,
                        &mut pending_batch,
                        &mut next_flush_deadline,
                        &mut usage,
                        &mut saw_done_sentinel,
                    )?;
                }

                if saw_done_sentinel {
                    break;
                }
            }
        }
    }

    if !pending_batch.is_empty() {
        let cpu_ms = flush_coalesced_batch(
            &mut committed_content,
            &mut pending_batch,
            &mut line_count_acc,
        );
        coalesced_flushes += 1;
        flush_cpu_samples_ms.push(cpu_ms);
    }
    std::hint::black_box(line_count_acc);

    let total_ms = req_start.elapsed().as_millis() as u64;
    let recorded_ttft = ttft_ms.unwrap_or(total_ms);
    let output_tokens = usage
        .map(|u| u.output_tokens)
        .unwrap_or(token_chunks_received as u64);
    let latency = ResponseLatency::from_metrics(recorded_ttft, total_ms, output_tokens);

    Ok(ArenaColumnStreamResult {
        column_index,
        model_id,
        content: committed_content,
        token_chunks_received,
        coalesced_flushes,
        saw_done_sentinel,
        usage,
        latency,
        flush_cpu_samples_ms,
    })
}

#[allow(clippy::too_many_arguments)]
fn process_sse_payload(
    payload: &str,
    req_start: Instant,
    coalesce_window: Duration,
    ttft_ms: &mut Option<u64>,
    token_chunks_received: &mut usize,
    pending_batch: &mut String,
    next_flush_deadline: &mut Option<tokio::time::Instant>,
    usage: &mut Option<TokenUsage>,
    saw_done_sentinel: &mut bool,
) -> Result<()> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed == "[DONE]" {
        *saw_done_sentinel = true;
        return Ok(());
    }

    let parsed: Value =
        serde_json::from_str(trimmed).context("invalid JSON in SSE data payload")?;

    if let Some(u) = parsed.get("usage").filter(|v| !v.is_null()) {
        let input_tokens = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output_tokens = u
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached_tokens = u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reasoning_tokens = u
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        *usage = Some(TokenUsage {
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cached_tokens,
        });
    }

    if let Some(choices) = parsed.get("choices").and_then(Value::as_array)
        && let Some(first) = choices.first()
        && let Some(content_delta) = first
            .get("delta")
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
        && !content_delta.is_empty()
    {
        if ttft_ms.is_none() {
            *ttft_ms = Some(req_start.elapsed().as_millis() as u64);
        }
        *token_chunks_received += 1;
        pending_batch.push_str(content_delta);
        if next_flush_deadline.is_none() {
            *next_flush_deadline = Some(tokio::time::Instant::now() + coalesce_window);
        }
    }

    Ok(())
}

/// Applies one coalesced 8 ms delta batch to the column buffer and computes
/// incremental Markdown block/line state, returning CPU elapsed time in milliseconds.
fn flush_coalesced_batch(
    committed_content: &mut String,
    pending_batch: &mut String,
    line_count_acc: &mut usize,
) -> f64 {
    let t0 = Instant::now();
    committed_content.push_str(pending_batch);
    // Simulate lightweight per-frame UI state accounting (newline & code-fence scan on batch).
    let batch_newlines = pending_batch.bytes().filter(|&b| b == b'\n').count();
    *line_count_acc = line_count_acc.wrapping_add(batch_newlines + 1);
    pending_batch.clear();
    std::hint::black_box(committed_content.len());
    t0.elapsed().as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_sse_parser_handles_split_multibyte_utf8_and_crlf() {
        let mut parser = IncrementalSseParser::new();
        let raw = "\u{FEFF}: OPENROUTER PROCESSING\r\ndata: {\"delta\":\"320 µs — 🦀 ✓\"}\r\n\r\ndata: [DONE]\n\n";
        let bytes = raw.as_bytes();

        let mut events = Vec::new();
        // Feed 1 byte at a time to split every multi-byte UTF-8 sequence across chunks!
        for b in bytes {
            let mut chunk_events = parser
                .push_bytes(std::slice::from_ref(b))
                .expect("valid line decode");
            events.append(&mut chunk_events);
        }
        events.extend(parser.finish_eof().expect("eof decode"));

        assert_eq!(
            events,
            vec![
                "{\"delta\":\"320 µs — 🦀 ✓\"}".to_owned(),
                "[DONE]".to_owned()
            ]
        );
    }
}
