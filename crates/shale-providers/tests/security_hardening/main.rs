//! Adversarial security & reliability hardening tests for `shale-providers`.
//!
//! All tests run locally against ephemeral `127.0.0.1:0` mock servers with zero
//! external network access.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;

use std::sync::Arc;

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;

use axum::body::Body;

use axum::extract::Query;

use axum::http::{HeaderMap, StatusCode};

use axum::response::{IntoResponse, Response};

use axum::routing::post;

use base64::Engine as _;

use bytes::Bytes;

use futures::StreamExt;

use serde_json::{Value, json};

use shale_core::ids::{AttachmentId, ConversationId};

use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, SecretKey};

use shale_core::tree::{Attachment, AttachmentKind, Message};

use shale_providers::{
    ALLOWED_IMAGE_MIMES, AnthropicProvider, ChatRequest, GeminiProvider, LlmProvider,
    MAX_EVENT_BYTES, MAX_IMAGE_BASE64_BYTES, MAX_IMAGE_BYTES, MAX_INLINE_TEXT_BYTES,
    MAX_LINE_BYTES, MAX_TOOL_CALL_ARG_BYTES, MAX_TOOL_CALLS_PER_TURN, OpenAiProvider,
    ProviderError, SseParser, StreamPart, build_provider, redact,
};

use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

mod attachments_and_secrets;
mod url_and_sse_limits;

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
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

fn cfg(kind: ProviderKind, base_url: impl Into<String>) -> ProviderConfig {
    let mut c = ProviderConfig::for_kind(kind);
    c.base_url = base_url.into();
    c
}

fn user_msg_with_attachments(text: &str, attachments: Vec<Attachment>) -> Message {
    let mut m = Message::user(ConversationId::new(), None, text);
    m.attachments = attachments;
    m
}

fn image_attachment(name: &str, mime: &str, raw_bytes: &[u8]) -> Attachment {
    let encoded = base64::engine::general_purpose::STANDARD.encode(raw_bytes);
    Attachment {
        id: AttachmentId::new(),
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: raw_bytes.len() as u64,
        path: None,
        data_base64: Some(encoded),
        blob_sha256: None,
    }
}

fn text_attachment(name: &str, content: &[u8]) -> Attachment {
    let encoded = base64::engine::general_purpose::STANDARD.encode(content);
    Attachment {
        id: AttachmentId::new(),
        name: name.to_owned(),
        mime_type: "text/plain".to_owned(),
        kind: AttachmentKind::File,
        size_bytes: content.len() as u64,
        path: None,
        data_base64: Some(encoded),
        blob_sha256: None,
    }
}
