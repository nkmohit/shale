//! Regression tests for Issues #39 and #50 covering tool-call streaming
//! truncation, globally unique synthetic call IDs, Anthropic interleaved
//! thinking & `content_block.input`, Anthropic/Gemini/OpenAI-compat wire
//! compatibility, schema sanitization, and model-discovery pagination.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::{HashMap, HashSet};

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;

use axum::body::Body;

use axum::http::StatusCode;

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
    ChatRequest, FinishReason, ProviderError, StreamPart, build_provider, sanitize_openapi_schema,
};

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

mod anthropic_and_gemini;
mod base_url_fallback;
mod discovery_and_compat;
mod truncation_and_signatures;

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

fn user_msg(conv_id: ConversationId, text: &str) -> Message {
    Message::user(conv_id, None, text)
}
