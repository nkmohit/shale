//! End-to-end wire and mock-server tests for `shale-providers`.
//!
//! Every test runs against a local `axum` server bound to `127.0.0.1:0` with
//! zero external network access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use std::time::{Duration, Instant};

use axum::Router;

use axum::body::Body;

use axum::extract::Query;

use axum::http::{HeaderMap, StatusCode, Uri};

use axum::response::{IntoResponse, Response};

use axum::routing::{get, post};

use bytes::Bytes;

use futures::StreamExt;

use serde_json::{Value, json};

use shale_core::ids::ConversationId;

use shale_core::mcp::{McpToolSpec, ToolApprovalState, ToolCallOutput, ToolCallRecord};

use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};

use shale_core::tree::{Message, MessageStatus};

use shale_providers::{
    ChatRequest, CoalesceConfig, CoalescedEvent, DEFAULT_COALESCE_WINDOW, FinishReason,
    PromptReuse, ProviderError, StreamPart, build_provider, coalesce_stream,
    detect_local_servers_at,
};

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

mod anthropic_and_gemini;
mod azure;
mod local_models;
mod local_runtime;
mod openai;
mod openai_reasoning_replay;
mod streaming_and_billing;

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn sse_response(chunks: Vec<Bytes>) -> Response {
    let stream = futures::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn provider_cfg(kind: ProviderKind, base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg
}

fn sample_user_msg(text: &str) -> Message {
    Message::user(ConversationId::new(), None, text)
}
