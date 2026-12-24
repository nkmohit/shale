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

mod chat;
mod client;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::seed::DEFAULT_SEED;

use chat::handle_chat_completions;
pub use chat::{compute_token_emit_offsets, expected_response_tokens};
pub use client::{
    ArenaColumnStreamResult, ArenaThroughputReport, IncrementalSseParser, consume_arena_streams,
};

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
