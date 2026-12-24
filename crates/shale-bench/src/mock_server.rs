//! OpenAI-compatible `axum` mock SSE streaming server and real `shale-providers`
//! 8 ms frame-coalesced parallel Arena stream consumer.
//!
//! Endpoints:
//! - `GET /health`
//! - `GET /v1/models` (and `/models`) — returns 4 distinct Arena mock models
//! - `POST /v1/images/generations` — returns a 1x1 PNG as `b64_json` or, for `dall-e-*`, a URL.
//! - `POST /v1/chat/completions` (and `/chat/completions`) — streams deterministic
//!   Markdown + Rust code + benchmark table chunks with seeded burst/jitter pacing
//!   around `--tps` (so 8 ms coalescing merges real multi-token bursts), configurable
//!   TTFT (`--ttft-ms`), optional `reasoning_content` & incremental `tool_calls` deltas,
//!   fault injection (`HTTP 429`, `HTTP 500`, mid-stream truncation), final empty-choices
//!   `usage` chunk, and `data: [DONE]`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shale_core::markdown::{split_frozen_and_tail, split_markdown_blocks};
use shale_core::{
    ConversationId, Message, ModelParams, ProviderConfig, ProviderId, ProviderKind,
    ResponseLatency, TokenUsage,
};
use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, LlmProvider, OpenAiProvider, PartStream,
    StreamPart, coalesce_stream,
};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::seed::{DEFAULT_SEED, DeterministicRng};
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

/// Default maximum tokens grouped into a realistic burst during mock SSE emission.
pub const DEFAULT_BURST_SIZE: usize = 3;

/// Default deterministic inter-burst jitter ratio (`0.0` = none, `0.35` = ±35% burst interval jitter).
pub const DEFAULT_JITTER_RATIO: f64 = 0.35;

/// Optional deterministic fault-injection mode for resilience and retry testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockFaultInjection {
    /// Normal healthy stream completion.
    #[default]
    None,
    /// Respond to `/v1/chat/completions` with `HTTP 429 Too Many Requests` (`Retry-After: 0`).
    Http429,
    /// Respond to `/v1/chat/completions` with `HTTP 500 Internal Server Error`.
    Http500,
    /// Abruptly drop the SSE body after emitting `after_tokens` content tokens (no `finish_reason`, no `[DONE]`).
    TruncateAfter { after_tokens: usize },
}

impl MockFaultInjection {
    /// Parses CLI fault strings (`none`, `http-429`, `http-500`, `truncate-after=N`).
    pub fn parse(raw: &str) -> Result<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "none" | "" => Ok(Self::None),
            "429" | "http-429" | "http_429" => Ok(Self::Http429),
            "500" | "http-500" | "http_500" => Ok(Self::Http500),
            other => {
                if let Some(n_str) = other
                    .strip_prefix("truncate-after=")
                    .or_else(|| other.strip_prefix("truncate_after="))
                {
                    let after_tokens = n_str.parse::<usize>().with_context(|| {
                        format!("invalid token count '{n_str}' in --fault '{raw}'")
                    })?;
                    Ok(Self::TruncateAfter { after_tokens })
                } else {
                    bail!(
                        "unknown --fault value '{raw}' (expected none, http-429, http-500, or truncate-after=N)"
                    );
                }
            }
        }
    }
}

/// Configuration for the OpenAI-compatible mock SSE server.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MockServerConfig {
    pub bind_addr: SocketAddr,
    /// Target average output token emission rate per stream (default `80.0` tok/s).
    pub tokens_per_sec: f64,
    /// Simulated time-to-first-token delay in milliseconds (default `120` ms for CLI, configurable for CI).
    pub ttft_ms: u64,
    /// Default number of streamed token chunks per response when not capped lower by request `max_tokens`.
    pub tokens_per_response: usize,
    /// Deterministic seed controlling token variation and burst/jitter pacing across models.
    pub seed: u64,
    /// Maximum tokens emitted per tightly-spaced burst (`1` = strictly uniform pacing; default `3`).
    pub burst_size: usize,
    /// Deterministic inter-burst timing jitter ratio in `[0.0, 0.85]` (default `0.35`).
    pub jitter_ratio: f64,
    /// Emit `delta.reasoning_content` chunks prior to visible answer content.
    pub emit_reasoning: bool,
    /// Emit incremental `delta.tool_calls` fragments and terminate with `finish_reason: "tool_calls"`.
    pub emit_tool_calls: bool,
    /// Optional HTTP or mid-stream fault injection for stress/resilience benchmarks.
    pub fault_injection: MockFaultInjection,
}

impl Default for MockServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 11_499)),
            tokens_per_sec: 80.0,
            ttft_ms: 120,
            tokens_per_response: 200,
            seed: DEFAULT_SEED,
            burst_size: DEFAULT_BURST_SIZE,
            jitter_ratio: DEFAULT_JITTER_RATIO,
            emit_reasoning: false,
            emit_tool_calls: false,
            fault_injection: MockFaultInjection::None,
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
            burst_size: DEFAULT_BURST_SIZE,
            jitter_ratio: DEFAULT_JITTER_RATIO,
            emit_reasoning: false,
            emit_tool_calls: false,
            fault_injection: MockFaultInjection::None,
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

/// Builds the `axum` [`Router`] serving `/health`, `/v1/models`, `/v1/chat/completions`,
/// and `/v1/images/generations`.
fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/v1/models", get(handle_list_models))
        .route("/models", get(handle_list_models))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/chat/completions", post(handle_chat_completions))
        .route("/v1/images/generations", post(handle_generate_image))
        .route("/v1/images/files/mock.png", get(handle_image_file))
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
        "  Stream profile:    {:.1} tok/s | TTFT {} ms | {} tokens/reply | burst={} | jitter={:.2}",
        config.tokens_per_sec,
        config.ttft_ms,
        config.tokens_per_response,
        config.burst_size,
        config.jitter_ratio
    );
    if config.emit_reasoning
        || config.emit_tool_calls
        || config.fault_injection != MockFaultInjection::None
    {
        println!(
            "  Fidelity options:  reasoning={} | tool_calls={} | fault={:?}",
            config.emit_reasoning, config.emit_tool_calls, config.fault_injection
        );
    }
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
        "burst_size": state.config.burst_size,
        "jitter_ratio": state.config.jitter_ratio,
        "emit_reasoning": state.config.emit_reasoning,
        "emit_tool_calls": state.config.emit_tool_calls,
        "fault_injection": state.config.fault_injection,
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

/// A 1x1 PNG, base64 encoded.
pub const MOCK_IMAGE_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

/// Answers `/v1/images/generations` the way OpenAI does: `dall-e-*` models link to
/// the image and report no usage, every other model inlines it as `b64_json`.
async fn handle_generate_image(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Json<Value> {
    state.requests_served.fetch_add(1, Ordering::Relaxed);
    let model = request["model"].as_str().unwrap_or_default();
    if model.starts_with("dall-e") {
        let host = headers
            .get("host")
            .and_then(|h| h.to_str().ok())
            .unwrap_or("127.0.0.1");
        return Json(json!({
            "created": 1_768_467_600_u64,
            "data": [{ "url": format!("http://{host}/v1/images/files/mock.png") }],
        }));
    }
    Json(json!({
        "created": 1_768_467_600_u64,
        "data": [{ "b64_json": MOCK_IMAGE_PNG_BASE64 }],
        "usage": { "input_tokens": 1_000, "output_tokens": 1_000, "total_tokens": 2_000 },
    }))
}

async fn handle_image_file() -> ([(&'static str, &'static str); 1], Vec<u8>) {
    (
        [("content-type", "image/png")],
        shale_core::decode_base64(MOCK_IMAGE_PNG_BASE64).unwrap_or_default(),
    )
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

/// Computes deterministic per-token emission offsets relative to TTFT (`t = 0`).
///
/// When `burst_size >= 2`, tokens are grouped into deterministic seeded bursts of
/// `2..=burst_size` chunks spaced `0.5–1.2 ms` apart (matching real LLM decode/framing
/// bursts so an 8 ms coalescer merges multi-token windows even at 80 tok/s), while
/// anchoring inter-burst starts to `idx / tps` (plus bounded jitter) to preserve the
/// exact long-term average token rate.
#[must_use]
pub fn compute_token_emit_offsets(
    token_count: usize,
    tokens_per_sec: f64,
    burst_size: usize,
    jitter_ratio: f64,
    seed: u64,
    model: &str,
) -> Vec<Duration> {
    if token_count == 0 {
        return Vec::new();
    }

    let tps = tokens_per_sec.max(1.0);
    let jitter = jitter_ratio.clamp(0.0, 0.85);
    let mut offsets = Vec::with_capacity(token_count);

    if burst_size <= 1 && jitter <= f64::EPSILON {
        for idx in 0..token_count {
            offsets.push(Duration::from_secs_f64((idx as f64) / tps));
        }
        return offsets;
    }

    let model_hash = model.bytes().fold(seed ^ 0xB057_4E17, |acc, b| {
        acc.wrapping_mul(0x100_0000_01B3).wrapping_add(u64::from(b))
    });
    let mut rng = DeterministicRng::new(model_hash);

    let max_burst = burst_size.max(1);
    let mut idx = 0usize;
    let mut prev_secs = 0.0_f64;

    while idx < token_count {
        let remaining = token_count - idx;
        let burst_len = if max_burst >= 2 && remaining >= 2 {
            let span = (max_burst - 1) as u64;
            let chosen = 2 + (rng.next_u64() % span) as usize;
            chosen.min(remaining)
        } else {
            1
        };

        let burst_start_secs = if idx == 0 {
            0.0
        } else {
            let ideal_secs = (idx as f64) / tps;
            let burst_period = (burst_len as f64) / tps;
            let unit_noise = ((rng.next_u64() % 2_001) as f64 / 1_000.0) - 1.0;
            let jittered = ideal_secs + unit_noise * jitter * burst_period * 0.45;
            jittered.max(prev_secs + 0.000_5)
        };

        offsets.push(Duration::from_secs_f64(burst_start_secs));
        prev_secs = burst_start_secs;

        for _ in 1..burst_len {
            // Sub-millisecond to 1.2 ms intra-burst spacing ensures bursts land inside
            // an 8 ms coalescing frame even on loaded CI runners.
            let intra_ms = 0.45 + ((rng.next_u64() % 750) as f64 / 1_000.0);
            prev_secs += intra_ms / 1_000.0;
            offsets.push(Duration::from_secs_f64(prev_secs));
        }

        idx += burst_len;
    }

    offsets
}

async fn handle_chat_completions(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<MockChatRequest>,
) -> Response {
    let req_num = state.requests_served.fetch_add(1, Ordering::Relaxed) + 1;

    match state.config.fault_injection {
        MockFaultInjection::Http429 => {
            let mut resp = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({
                    "error": {
                        "message": "mock rate limit exceeded",
                        "type": "rate_limit_error",
                        "code": "rate_limit_exceeded"
                    }
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("0"));
            return resp;
        }
        MockFaultInjection::Http500 => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": {
                        "message": "mock upstream server error",
                        "type": "server_error",
                        "code": "internal_error"
                    }
                })),
            )
                .into_response();
        }
        MockFaultInjection::None | MockFaultInjection::TruncateAfter { .. } => {}
    }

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
    let reasoning_chunks = if state.config.emit_reasoning {
        expected_reasoning_chunks(&model)
    } else {
        Vec::new()
    };
    let reasoning_tokens = reasoning_chunks.len() as u64;
    let completion_id = format!("chatcmpl-shale-{req_num:06}");
    let created_unix = 1_768_467_600_u64;
    let is_stream = req.stream.unwrap_or(true);

    if !is_stream {
        if state.config.ttft_ms > 0 {
            tokio::time::sleep(Duration::from_millis(state.config.ttft_ms)).await;
        }
        let full_text: String = tokens.concat();
        let out_len = tokens.len() as u64;
        let mut msg_obj = json!({
            "role": "assistant",
            "content": full_text,
        });
        if !reasoning_chunks.is_empty()
            && let Some(obj) = msg_obj.as_object_mut()
        {
            obj.insert(
                "reasoning_content".to_owned(),
                Value::String(reasoning_chunks.concat()),
            );
        }
        return Json(json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created_unix,
            "model": model,
            "choices": [{
                "index": 0,
                "message": msg_obj,
                "finish_reason": if state.config.emit_tool_calls { "tool_calls" } else { "stop" }
            }],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": out_len,
                "total_tokens": prompt_tokens + out_len,
                "prompt_tokens_details": { "cached_tokens": 0 },
                "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
            }
        }))
        .into_response();
    }

    let ttft_ms = state.config.ttft_ms;
    let truncate_after = match state.config.fault_injection {
        MockFaultInjection::TruncateAfter { after_tokens } => Some(after_tokens),
        _ => None,
    };
    let emit_tool_calls = state.config.emit_tool_calls;
    let offsets = compute_token_emit_offsets(
        tokens.len(),
        state.config.tokens_per_sec,
        state.config.burst_size,
        state.config.jitter_ratio,
        state.config.seed,
        &model,
    );

    let sse_stream = futures::stream::unfold(
        SseStreamState::Init {
            completion_id,
            created_unix,
            model,
            tokens,
            offsets,
            reasoning_chunks,
            prompt_tokens,
            reasoning_tokens,
            ttft_ms,
            emit_tool_calls,
            truncate_after,
        },
        |step| async move {
            match step {
                SseStreamState::Init {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    offsets,
                    reasoning_chunks,
                    prompt_tokens,
                    reasoning_tokens,
                    ttft_ms,
                    emit_tool_calls,
                    truncate_after,
                } => {
                    if ttft_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(ttft_ms)).await;
                    }
                    let origin = tokio::time::Instant::now();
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

                    for r_chunk in &reasoning_chunks {
                        payload.push_str(&format_sse_data(&json!({
                            "id": completion_id,
                            "object": "chat.completion.chunk",
                            "created": created_unix,
                            "model": model,
                            "choices": [{
                                "index": 0,
                                "delta": { "reasoning_content": r_chunk },
                                "finish_reason": Value::Null
                            }],
                            "usage": Value::Null
                        })));
                    }

                    if truncate_after == Some(0) {
                        return Some((
                            Ok::<Bytes, Infallible>(Bytes::from(payload)),
                            SseStreamState::Done,
                        ));
                    }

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

                    let next_state = if truncate_after.is_some_and(|cap| next_idx >= cap) {
                        SseStreamState::Done
                    } else if next_idx < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            offsets,
                            prompt_tokens,
                            reasoning_tokens,
                            origin,
                            idx: next_idx,
                            emit_tool_calls,
                            truncate_after,
                        }
                    } else if emit_tool_calls {
                        SseStreamState::ToolCalls {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                            finish_reason: "stop",
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::Streaming {
                    completion_id,
                    created_unix,
                    model,
                    tokens,
                    offsets,
                    prompt_tokens,
                    reasoning_tokens,
                    origin,
                    idx,
                    emit_tool_calls,
                    truncate_after,
                } => {
                    let offset = offsets.get(idx).copied().unwrap_or(Duration::ZERO);
                    let deadline = origin + offset;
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

                    let next_idx = idx + 1;
                    let next_state = if truncate_after.is_some_and(|cap| next_idx >= cap) {
                        SseStreamState::Done
                    } else if next_idx < tokens.len() {
                        SseStreamState::Streaming {
                            completion_id,
                            created_unix,
                            model,
                            tokens,
                            offsets,
                            prompt_tokens,
                            reasoning_tokens,
                            origin,
                            idx: next_idx,
                            emit_tool_calls,
                            truncate_after,
                        }
                    } else if emit_tool_calls {
                        SseStreamState::ToolCalls {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                        }
                    } else {
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens: tokens.len() as u64,
                            reasoning_tokens,
                            finish_reason: "stop",
                        }
                    };

                    Some((Ok::<Bytes, Infallible>(Bytes::from(payload)), next_state))
                }
                SseStreamState::ToolCalls {
                    completion_id,
                    created_unix,
                    model,
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens,
                } => {
                    let arg_frag_1 = format!("{{\"model\":\"{model}\",");
                    let arg_frag_2 = "\"stage\":\"arena\"}";
                    let mut payload = String::with_capacity(512);
                    payload.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": format!("call_bench_{completion_id}"),
                                    "type": "function",
                                    "function": {
                                        "name": "bench__inspect",
                                        "arguments": arg_frag_1
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    })));
                    payload.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "function": {
                                        "arguments": arg_frag_2
                                    }
                                }]
                            },
                            "finish_reason": Value::Null
                        }],
                        "usage": Value::Null
                    })));

                    Some((
                        Ok::<Bytes, Infallible>(Bytes::from(payload)),
                        SseStreamState::Trailer {
                            completion_id,
                            created_unix,
                            model,
                            prompt_tokens,
                            completion_tokens,
                            reasoning_tokens,
                            finish_reason: "tool_calls",
                        },
                    ))
                }
                SseStreamState::Trailer {
                    completion_id,
                    created_unix,
                    model,
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens,
                    finish_reason,
                } => {
                    let mut trailer = String::with_capacity(512);
                    trailer.push_str(&format_sse_data(&json!({
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created_unix,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": finish_reason
                        }],
                        "usage": Value::Null
                    })));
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
                            "completion_tokens_details": { "reasoning_tokens": reasoning_tokens }
                        }
                    })));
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
        offsets: Vec<Duration>,
        reasoning_chunks: Vec<String>,
        prompt_tokens: u64,
        reasoning_tokens: u64,
        ttft_ms: u64,
        emit_tool_calls: bool,
        truncate_after: Option<usize>,
    },
    Streaming {
        completion_id: String,
        created_unix: u64,
        model: String,
        tokens: Vec<String>,
        offsets: Vec<Duration>,
        prompt_tokens: u64,
        reasoning_tokens: u64,
        origin: tokio::time::Instant,
        idx: usize,
        emit_tool_calls: bool,
        truncate_after: Option<usize>,
    },
    ToolCalls {
        completion_id: String,
        created_unix: u64,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: u64,
    },
    Trailer {
        completion_id: String,
        created_unix: u64,
        model: String,
        prompt_tokens: u64,
        completion_tokens: u64,
        reasoning_tokens: u64,
        finish_reason: &'static str,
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

fn expected_reasoning_chunks(model: &str) -> Vec<String> {
    vec![
        format!("Evaluating Arena stream pacing for `{model}`: "),
        "checking 8 ms frame coalescer batching ".to_owned(),
        "and incremental Markdown block freezing ".to_owned(),
        "before emitting final structured summary.".to_owned(),
    ]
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

    #[test]
    fn burst_jitter_schedule_is_deterministic_monotonic_and_groups_intra_burst_tokens() {
        let a = compute_token_emit_offsets(200, 80.0, 3, 0.35, DEFAULT_SEED, "shale-mock-alpha");
        let b = compute_token_emit_offsets(200, 80.0, 3, 0.35, DEFAULT_SEED, "shale-mock-alpha");
        assert_eq!(a, b);
        assert_eq!(a.len(), 200);
        assert_eq!(a[0], Duration::ZERO);

        let mut intra_burst_pairs = 0usize;
        for w in a.windows(2) {
            assert!(w[1] >= w[0], "schedule must be monotonic");
            if w[1].saturating_sub(w[0]) < Duration::from_millis(4) {
                intra_burst_pairs += 1;
            }
        }
        assert!(
            intra_burst_pairs >= 80,
            "expected multi-token bursts (< 4ms intra-burst gap) for 8ms coalescing, got {intra_burst_pairs}"
        );

        // Average rate across 200 tokens at 80 tok/s should stay near 2.5 seconds.
        let total_secs = a.last().copied().unwrap_or(Duration::ZERO).as_secs_f64();
        assert!(
            (2.0..=3.0).contains(&total_secs),
            "expected ~2.5s total duration at 80 tok/s, got {total_secs:.3}s"
        );
    }

    #[test]
    fn parses_mock_fault_injection_flags() {
        assert_eq!(
            MockFaultInjection::parse("none").expect("none"),
            MockFaultInjection::None
        );
        assert_eq!(
            MockFaultInjection::parse("http-429").expect("429"),
            MockFaultInjection::Http429
        );
        assert_eq!(
            MockFaultInjection::parse("http-500").expect("500"),
            MockFaultInjection::Http500
        );
        assert_eq!(
            MockFaultInjection::parse("truncate-after=12").expect("truncate"),
            MockFaultInjection::TruncateAfter { after_tokens: 12 }
        );
        assert!(MockFaultInjection::parse("bogus").is_err());
    }
}
