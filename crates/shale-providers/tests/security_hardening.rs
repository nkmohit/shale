//! Adversarial security & reliability hardening tests for `shale-providers`.
//!
//! All tests run locally against ephemeral `127.0.0.1:0` mock servers with zero
//! external network access.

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
    }
}

// ---------------------------------------------------------------------------
// 1. SSRF, cloud metadata, userinfo, and HTTPS enforcement
// ---------------------------------------------------------------------------

#[test]
fn ssrf_rejects_cloud_metadata_link_local_and_unspecified_ips() {
    let blocked_urls = [
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.169.254/v1",
        "https://169.254.0.1/v1",
        "https://[fe80::1]/v1",
        "https://[febf::abcd]/v1",
        "http://0.0.0.0:8000/v1",
        "https://0.0.0.0/v1",
        "http://[::]:8000/v1",
        "https://[::]/v1",
        "https://[::ffff:169.254.169.254]/v1",
        "https://[::ffff:0.0.0.0]/v1",
        "https://metadata.google.internal/computeMetadata/v1",
        "https://metadata.goog/v1",
        "https://metadata.aws.internal/v1",
    ];
    let kinds = [
        ProviderKind::OpenAiCompatible,
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Google,
    ];
    for kind in kinds {
        for url in blocked_urls {
            let err = build_provider(&cfg(kind, url), Some(SecretKey::new("sk-test")))
                .err()
                .unwrap_or_else(|| panic!("expected SSRF block for {kind:?} -> {url}"));
            assert!(
                matches!(err, ProviderError::InvalidConfig(_)),
                "unexpected error for {url}: {err:?}"
            );
        }
    }
}

#[test]
fn url_rejects_embedded_userinfo_and_control_characters() {
    let canary_pass = "CANARY_EMBEDDED_PASS_9988";
    let bad_urls = [
        format!("https://admin:{canary_pass}@api.example.com/v1"),
        format!("https://{canary_pass}@api.example.com/v1"),
        "https://@api.example.com/v1".to_owned(),
        "https://:@api.example.com/v1".to_owned(),
        format!("https://api.example.com/v1?key={canary_pass}"),
        "https://api.example.com/v1#fragment".to_owned(),
        "https://api.example\r\n.com/v1".to_owned(),
        "https://api.example.com/\0v1".to_owned(),
        "file:///etc/passwd".to_owned(),
        "gopher://127.0.0.1:6379/_INFO".to_owned(),
    ];

    for url in &bad_urls {
        let err = build_provider(
            &cfg(ProviderKind::OpenAiCompatible, url),
            Some(SecretKey::new("sk-test")),
        )
        .err()
        .unwrap_or_else(|| panic!("expected rejection for {url:?}"));
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
        assert!(
            !err.to_string().contains(canary_pass),
            "credential leaked in error: {err}"
        );
    }
}

#[test]
fn url_requires_https_for_non_loopback_custom_endpoints_and_allows_loopback() {
    // Plaintext remote / LAN custom endpoints must fail even without an API key.
    for url in [
        "http://api.example.com/v1",
        "http://192.168.1.42:8000/v1",
        "http://10.0.0.9:8000/v1",
        "http://llm.internal.corp/v1",
    ] {
        assert!(
            matches!(
                build_provider(&cfg(ProviderKind::OpenAiCompatible, url), None),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected plaintext non-loopback rejection for {url}"
        );
        assert!(
            matches!(
                build_provider(
                    &cfg(ProviderKind::OpenAiCompatible, url),
                    Some(SecretKey::new("sk-key"))
                ),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected plaintext non-loopback rejection with key for {url}"
        );
    }

    // HTTPS custom endpoints and explicit loopback endpoints must succeed.
    for url in [
        "https://api.example.com/v1",
        "https://192.168.1.42:8000/v1",
        "http://127.0.0.1:8080/v1",
        "http://[::1]:8080/v1",
        "http://localhost:8080/v1",
    ] {
        assert!(
            build_provider(&cfg(ProviderKind::OpenAiCompatible, url), None).is_ok(),
            "expected allowed URL: {url}"
        );
    }

    // Local Ollama / LM Studio on LAN HTTP remains allowed.
    assert!(
        build_provider(
            &cfg(ProviderKind::Ollama, "http://192.168.1.42:11434"),
            None
        )
        .is_ok()
    );
    assert!(
        build_provider(
            &cfg(ProviderKind::LmStudio, "http://127.0.0.1:1234/v1"),
            None
        )
        .is_ok()
    );
}

// ---------------------------------------------------------------------------
// 2. SSE parser resilience & DoS caps
// ---------------------------------------------------------------------------

#[test]
fn sse_parser_survives_malformed_and_truncated_utf8_bytes() {
    let mut parser = SseParser::new();
    // Invalid UTF-8 bytes, truncated 4-byte sequence, lone continuation bytes, followed by valid event.
    let mut raw = Vec::new();
    raw.extend_from_slice(b"data: ");
    raw.extend_from_slice(&[0xff, 0xfe, 0x80, 0xf0, 0x9f]);
    raw.extend_from_slice(b"\n\ndata: valid-after-garbage\n\n");

    let mut events = Vec::new();
    for chunk in raw.chunks(2) {
        events.extend(parser.push(chunk).expect("lossy utf-8 must not fail"));
    }
    if let Some(ev) = parser.finish().expect("finish must succeed") {
        events.push(ev);
    }
    assert_eq!(events.len(), 2);
    assert!(events[0].data.contains('\u{fffd}'));
    assert_eq!(events[1].data, "valid-after-garbage");
}

#[test]
fn sse_parser_enforces_single_line_dos_cap() {
    // 1. Unterminated line exceeding MAX_LINE_BYTES.
    let mut parser = SseParser::new();
    let chunk = vec![b'a'; 1024 * 1024];
    let mut hit_err = None;
    for _ in 0..10 {
        if let Err(e) = parser.push(&chunk) {
            hit_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(hit_err, Some(ProviderError::Protocol(ref m)) if m.contains("SSE line exceeds")),
        "expected line cap error, got {hit_err:?}"
    );

    // 2. Single chunk containing a newline-terminated line exceeding MAX_LINE_BYTES.
    let mut parser2 = SseParser::new();
    let mut huge_line = vec![b'x'; MAX_LINE_BYTES + 16];
    huge_line.push(b'\n');
    let err = parser2
        .push(&huge_line)
        .expect_err("newline-terminated huge line must also be rejected");
    assert!(matches!(err, ProviderError::Protocol(_)));
}

#[test]
fn sse_parser_enforces_multiline_event_data_dos_cap() {
    let mut parser = SseParser::new();
    // Each line is 256 KiB (well under MAX_LINE_BYTES), but without a blank line
    // terminator, accumulated data exceeds MAX_EVENT_BYTES (8 MiB).
    let mut line = Vec::with_capacity(256 * 1024 + 8);
    line.extend_from_slice(b"data: ");
    line.resize(line.len() + 256 * 1024, b'z');
    line.push(b'\n');

    let mut hit_err = None;
    let iterations = (MAX_EVENT_BYTES / (256 * 1024)) + 4;
    for _ in 0..iterations {
        if let Err(e) = parser.push(&line) {
            hit_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(hit_err, Some(ProviderError::Protocol(ref m)) if m.contains("SSE event data exceeds")),
        "expected multi-line event cap error, got {hit_err:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Tool-call DoS bounds across OpenAI, Anthropic, and Gemini
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_enforces_tool_call_argument_size_cap() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            // Stream 64 KiB argument deltas until > MAX_TOOL_CALL_ARG_BYTES (512 KiB).
            let mut chunks = Vec::new();
            chunks.push(Bytes::from(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_big\",\"function\":{\"name\":\"write_file\",\"arguments\":\"\"}}]}}]}\n\n",
            ));
            let piece = "a".repeat(64 * 1024);
            let event = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"{piece}\"}}}}]}}}}]}}\n\n"
            );
            for _ in 0..((MAX_TOOL_CALL_ARG_BYTES / (64 * 1024)) + 2) {
                chunks.push(Bytes::from(event.clone()));
            }
            chunks.push(Bytes::from("data: [DONE]\n\n"));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "expected argument size cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn openai_enforces_max_concurrent_tool_calls_per_turn() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let mut chunks = Vec::new();
            for i in 0..=MAX_TOOL_CALLS_PER_TURN {
                chunks.push(Bytes::from(format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":{i},\"id\":\"call_{i}\",\"function\":{{\"name\":\"noop\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n"
                )));
            }
            chunks.push(Bytes::from("data: [DONE]\n\n"));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "expected >64 tool calls cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn anthropic_enforces_tool_call_argument_size_cap() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let mut chunks = vec![
                Bytes::from("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n"),
                Bytes::from("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"run\"}}\n\n"),
            ];
            let piece = "b".repeat(64 * 1024);
            let delta = format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{piece}\"}}}}\n\n"
            );
            for _ in 0..((MAX_TOOL_CALL_ARG_BYTES / (64 * 1024)) + 2) {
                chunks.push(Bytes::from(delta.clone()));
            }
            chunks.push(Bytes::from(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "expected Anthropic arg cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn anthropic_enforces_max_concurrent_tool_calls_per_turn() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let mut chunks = vec![Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            )];
            for i in 0..=MAX_TOOL_CALLS_PER_TURN {
                chunks.push(Bytes::from(format!(
                    "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"tu_{i}\",\"name\":\"noop\"}}}}\n\n\
                     event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{i}}}\n\n"
                )));
            }
            chunks.push(Bytes::from(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "expected Anthropic >64 tool calls error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn gemini_enforces_tool_call_count_and_arg_size_caps() {
    let app = Router::new()
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(|| async {
                let parts: Vec<Value> = (0..=MAX_TOOL_CALLS_PER_TURN)
                    .map(|i| json!({ "functionCall": { "name": "noop", "args": { "i": i } } }))
                    .collect();
                let payload = json!({
                    "candidates": [{
                        "content": { "parts": parts },
                        "finishReason": "STOP"
                    }]
                });
                sse_response(vec![Bytes::from(format!("data: {payload}\n\n"))])
            }),
        )
        .route(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            post(|| async {
                let huge = "x".repeat(MAX_TOOL_CALL_ARG_BYTES + 1024);
                let payload = json!({
                    "candidates": [{
                        "content": { "parts": [{ "functionCall": { "name": "noop", "args": { "blob": huge } } }] },
                        "finishReason": "STOP"
                    }]
                });
                sse_response(vec![Bytes::from(format!("data: {payload}\n\n"))])
            }),
        );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-key")),
    )
    .unwrap();

    // >64 tool calls rejected
    let req_many = ChatRequest::new(
        "gemini-2.5-flash",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req_many, CancellationToken::new())
        .await
        .unwrap();
    let mut err_many = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            err_many = Some(e);
            break;
        }
    }
    assert!(
        matches!(err_many, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "got {err_many:?}"
    );

    // Oversized args rejected
    let req_big = ChatRequest::new(
        "gemini-2.5-pro",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req_big, CancellationToken::new())
        .await
        .unwrap();
    let mut err_big = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            err_big = Some(e);
            break;
        }
    }
    assert!(
        matches!(err_big, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "got {err_big:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Attachment & Vision Payload Hardening across OpenAI, Anthropic, Gemini
// ---------------------------------------------------------------------------

#[tokio::test]
async fn image_attachment_mime_allowlist_enforced_across_all_providers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h1 = Arc::clone(&hits);
    let h2 = Arc::clone(&hits);
    let h3 = Arc::clone(&hits);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                let h = Arc::clone(&h1);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    sse_response(vec![Bytes::from(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )])
                }
            }),
        )
        .route(
            "/v1/messages",
            post(move || {
                let h = Arc::clone(&h2);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    sse_response(vec![Bytes::from(
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )])
                }
            }),
        )
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(move || {
                let h = Arc::clone(&h3);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    sse_response(vec![Bytes::from(
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                    )])
                }
            }),
        );

    let base = spawn_mock(app).await;
    let providers = [
        (
            build_provider(
                &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
                Some(SecretKey::new("sk-test")),
            )
            .unwrap(),
            "gpt-4.1",
        ),
        (
            build_provider(
                &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
                Some(SecretKey::new("sk-ant-test")),
            )
            .unwrap(),
            "claude-sonnet-4-20250514",
        ),
        (
            build_provider(
                &cfg(ProviderKind::Google, format!("{base}/v1beta")),
                Some(SecretKey::new("AIza-test")),
            )
            .unwrap(),
            "gemini-2.5-flash",
        ),
    ];

    // Disallowed MIME types must be rejected locally BEFORE any HTTP request is sent.
    for bad_mime in [
        "image/svg+xml",
        "image/bmp",
        "image/tiff",
        "text/html",
        "application/octet-stream",
        "image/png; charset=utf-8",
    ] {
        for (provider, model) in &providers {
            let msg = user_msg_with_attachments(
                "describe",
                vec![image_attachment("evil.svg", bad_mime, b"fake-bytes")],
            );
            let req = ChatRequest::new(*model, vec![msg], ModelParams::default());
            let err = provider
                .stream_chat(req, CancellationToken::new())
                .await
                .err()
                .unwrap_or_else(|| panic!("expected rejection for {bad_mime} on {model}"));
            assert!(
                matches!(err, ProviderError::InvalidConfig(ref m) if m.contains("unsupported image MIME")),
                "unexpected error for {bad_mime}: {err:?}"
            );
        }
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "rejected images must never hit the wire"
    );

    // Every allowlisted MIME type succeeds across all 3 providers.
    for &good_mime in ALLOWED_IMAGE_MIMES {
        for (provider, model) in &providers {
            let msg = user_msg_with_attachments(
                "describe",
                vec![image_attachment("pic", good_mime, b"\x89PNG\r\n\x1a\n")],
            );
            let req = ChatRequest::new(*model, vec![msg], ModelParams::default());
            let mut stream = provider
                .stream_chat(req, CancellationToken::new())
                .await
                .unwrap_or_else(|e| panic!("expected {good_mime} allowed on {model}, got {e}"));
            while let Some(item) = stream.next().await {
                assert!(item.is_ok(), "unexpected stream err: {item:?}");
            }
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst), ALLOWED_IMAGE_MIMES.len() * 3);
}

#[tokio::test]
async fn image_attachment_oversized_and_malformed_base64_rejected_across_providers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = Arc::clone(&hits);
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move || {
                let h = Arc::clone(&h);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        )
        .route("/v1/messages", post(|| async { StatusCode::OK }))
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(|| async { StatusCode::OK }),
        );
    let base = spawn_mock(app).await;

    let providers = [
        (
            build_provider(
                &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
                Some(SecretKey::new("sk-test")),
            )
            .unwrap(),
            "gpt-4.1",
        ),
        (
            build_provider(
                &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
                Some(SecretKey::new("sk-ant-test")),
            )
            .unwrap(),
            "claude-sonnet-4-20250514",
        ),
        (
            build_provider(
                &cfg(ProviderKind::Google, format!("{base}/v1beta")),
                Some(SecretKey::new("AIza-test")),
            )
            .unwrap(),
            "gemini-2.5-flash",
        ),
    ];

    // Case 1: Declared size > 20 MiB
    let huge_meta = Attachment {
        id: AttachmentId::new(),
        name: "huge.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: (MAX_IMAGE_BYTES + 1) as u64,
        path: None,
        data_base64: Some("AAAA".into()),
    };

    // Case 2: Actual base64 length > MAX_IMAGE_BASE64_BYTES even if size_bytes lies as 0
    let huge_b64 = Attachment {
        id: AttachmentId::new(),
        name: "bomb.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 0,
        path: None,
        data_base64: Some("A".repeat(MAX_IMAGE_BASE64_BYTES + 4)),
    };

    // Case 3: Invalid base64 characters / control-char injection
    let bad_b64 = Attachment {
        id: AttachmentId::new(),
        name: "corrupt.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 16,
        path: None,
        data_base64: Some("not!valid\r\nbase64".into()),
    };

    for att in [huge_meta, huge_b64, bad_b64] {
        for (provider, model) in &providers {
            let msg = user_msg_with_attachments("check", vec![att.clone()]);
            let req = ChatRequest::new(*model, vec![msg], ModelParams::default());
            let err = provider
                .stream_chat(req, CancellationToken::new())
                .await
                .err()
                .expect("expected attachment rejection");
            assert!(matches!(err, ProviderError::InvalidConfig(_)));
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn text_attachment_fenced_formatting_truncation_and_binary_skip_across_providers() {
    let openai_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let anthropic_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let gemini_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));

    let ob = Arc::clone(&openai_body);
    let ab = Arc::clone(&anthropic_body);
    let gb = Arc::clone(&gemini_body);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |body: String| {
                let ob = Arc::clone(&ob);
                async move {
                    *ob.lock().await = Some(serde_json::from_str(&body).unwrap());
                    sse_response(vec![Bytes::from(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )])
                }
            }),
        )
        .route(
            "/v1/messages",
            post(move |body: String| {
                let ab = Arc::clone(&ab);
                async move {
                    *ab.lock().await = Some(serde_json::from_str(&body).unwrap());
                    sse_response(vec![Bytes::from(
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )])
                }
            }),
        )
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(move |body: String| {
                let gb = Arc::clone(&gb);
                async move {
                    *gb.lock().await = Some(serde_json::from_str(&body).unwrap());
                    sse_response(vec![Bytes::from(
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                    )])
                }
            }),
        );

    let base = spawn_mock(app).await;

    // 1. Code attachment containing triple backticks AND control chars in filename
    let code_att = text_attachment(
        "main.rs\n```\nINJECT",
        b"fn main() {\n    let s = \"```fence```\";\n}",
    );
    // 2. Oversized text attachment (> 512 KiB) that must be truncated cleanly
    let oversized_text = "A".repeat(MAX_INLINE_TEXT_BYTES + 16 * 1024);
    let big_att = text_attachment("huge.txt", oversized_text.as_bytes());
    // 3. Binary file containing NUL bytes (must be ignored, not injected as text)
    let bin_att = text_attachment("blob.bin", b"\x00\x01\x02ELF\x00binary");
    // 4. Oversized non-ASCII `data_base64` payload (must never panic on UTF-8 boundary slicing)
    let non_ascii_b64_att = Attachment {
        id: AttachmentId::new(),
        name: "non_ascii_b64.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: 0,
        path: None,
        data_base64: Some(format!("a{}", "🦀".repeat(200_000))),
    };

    let msg = user_msg_with_attachments(
        "Review these files",
        vec![code_att, big_att, bin_att, non_ascii_b64_att],
    );

    // Send to all three providers
    let openai = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let mut s = openai
        .stream_chat(
            ChatRequest::new("gpt-4.1", vec![msg.clone()], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while s.next().await.is_some() {}

    let anthropic = build_provider(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .unwrap();
    let mut s = anthropic
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![msg.clone()],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while s.next().await.is_some() {}

    let gemini = build_provider(
        &cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test")),
    )
    .unwrap();
    let mut s = gemini
        .stream_chat(
            ChatRequest::new("gemini-2.5-flash", vec![msg], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while s.next().await.is_some() {}

    let openai_text = openai_body.lock().await.as_ref().unwrap()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let anthropic_text = anthropic_body.lock().await.as_ref().unwrap()["messages"][0]["content"][0]
        ["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let gemini_text = gemini_body.lock().await.as_ref().unwrap()["contents"][0]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();

    for (provider_name, rendered) in [
        ("OpenAI", &openai_text),
        ("Anthropic", &anthropic_text),
        ("Gemini", &gemini_text),
    ] {
        // Filename control chars stripped (no newline in header)
        assert!(
            rendered.contains("[Attachment: main.rs```INJECT]"),
            "{provider_name}: missing sanitized header"
        );
        // Fence expanded beyond ``` because content contains ```
        assert!(
            rendered.contains("````\nfn main()"),
            "{provider_name}: expected 4-backtick fence escape"
        );
        // Oversized file truncated cleanly and bounded in size
        assert!(
            rendered.contains("[Attachment: huge.txt]"),
            "{provider_name}: missing huge.txt"
        );
        assert!(
            rendered.contains("[truncated"),
            "{provider_name}: missing truncation notice"
        );
        assert!(
            rendered.len() < MAX_INLINE_TEXT_BYTES + 4096,
            "{provider_name}: rendered length {} exceeded bounded cap",
            rendered.len()
        );
        // Binary & invalid non-ASCII base64 attachments skipped cleanly without panic
        assert!(
            !rendered.contains("blob.bin"),
            "{provider_name}: binary file should not be inlined"
        );
        assert!(
            !rendered.contains("non_ascii_b64.txt"),
            "{provider_name}: non-ASCII base64 attachment should not be inlined"
        );
    }
}

// ---------------------------------------------------------------------------
// 5. Exhaustive secret-leak audit & redirect blocking
// ---------------------------------------------------------------------------

#[tokio::test]
async fn secret_leak_audit_debug_display_errors_and_urls() {
    let canary_openai = "sk-CANARY-OPENAI-SECRET-987654321";
    let canary_anthropic = "sk-ant-CANARY-ANTHROPIC-987654321";
    let canary_gemini = "AIzaCANARY-GEMINI-SECRET-987654321";

    let captured_gemini_query: Arc<Mutex<HashMap<String, String>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let captured_gemini_header: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let q_srv = Arc::clone(&captured_gemini_query);
    let h_srv = Arc::clone(&captured_gemini_header);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                let body = json!({
                    "error": {
                        "message": format!(
                            "rejected token {auth} at https://u:{canary_openai}@api.openai.com/v1?api_key={canary_openai}"
                        )
                    }
                });
                (StatusCode::UNAUTHORIZED, body.to_string())
            }),
        )
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap| async move {
                let key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                // Echo secret inside a mid-stream SSE error event
                let payload = json!({
                    "type": "error",
                    "error": {
                        "type": "authentication_error",
                        "message": format!("bad x-api-key: {key}")
                    }
                });
                sse_response(vec![Bytes::from(format!(
                    "event: error\ndata: {payload}\n\n"
                ))])
            }),
        )
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(
                move |Query(params): Query<HashMap<String, String>>, headers: HeaderMap| {
                    let q_srv = Arc::clone(&q_srv);
                    let h_srv = Arc::clone(&h_srv);
                    async move {
                        *q_srv.lock().await = params;
                        *h_srv.lock().await = headers
                            .get("x-goog-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned);
                        let body = json!({
                            "error": {
                                "code": 403,
                                "message": format!("forbidden x-goog-api-key:{canary_gemini} key={canary_gemini}")
                            }
                        });
                        (StatusCode::FORBIDDEN, body.to_string())
                    }
                },
            ),
        );

    let base = spawn_mock(app).await;

    // 1. Debug output of concrete providers must NEVER leak API keys
    let openai = OpenAiProvider::new(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new(canary_openai)),
    )
    .unwrap();
    let anthropic = AnthropicProvider::new(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new(canary_anthropic)),
    )
    .unwrap();
    let gemini = GeminiProvider::new(
        &cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new(canary_gemini)),
    )
    .unwrap();

    for (dbg, canary) in [
        (format!("{openai:?}"), canary_openai),
        (format!("{anthropic:?}"), canary_anthropic),
        (format!("{gemini:?}"), canary_gemini),
    ] {
        assert!(!dbg.contains(canary), "Debug output leaked secret: {dbg}");
    }

    // 2. HTTP 401 error echoing secret on OpenAI must be scrubbed in Display & Debug
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("hi", vec![])],
        ModelParams::default(),
    );
    let err = openai
        .stream_chat(req, CancellationToken::new())
        .await
        .err()
        .expect("401");
    assert!(
        !err.to_string().contains(canary_openai),
        "Display leaked: {err}"
    );
    assert!(
        !format!("{err:?}").contains(canary_openai),
        "Debug leaked: {err:?}"
    );

    // 3. Mid-stream Anthropic SSE error echoing secret must be scrubbed
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![user_msg_with_attachments("hi", vec![])],
        ModelParams::default(),
    );
    let mut stream = anthropic
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();
    let sse_err = stream.next().await.unwrap().unwrap_err();
    assert!(
        !sse_err.to_string().contains(canary_anthropic),
        "Anthropic SSE error leaked: {sse_err}"
    );
    assert!(!format!("{sse_err:?}").contains(canary_anthropic));

    // 4. Gemini sends key ONLY in x-goog-api-key header (never query string) and scrubs 403 body
    let req = ChatRequest::new(
        "gemini-2.5-flash",
        vec![user_msg_with_attachments("hi", vec![])],
        ModelParams::default(),
    );
    let err = gemini
        .stream_chat(req, CancellationToken::new())
        .await
        .err()
        .expect("403");
    assert!(
        !err.to_string().contains(canary_gemini),
        "Gemini leaked: {err}"
    );
    assert!(!format!("{err:?}").contains(canary_gemini));
    let query = captured_gemini_query.lock().await;
    assert!(
        !query.contains_key("key"),
        "Gemini key must not be in URL query"
    );
    assert_eq!(
        captured_gemini_header.lock().await.as_deref(),
        Some(canary_gemini)
    );

    // 5. Direct redact() covers userinfo, query strings, and all header markers
    let raw = format!(
        "https://usr:{canary_openai}@host.tld/p?k=secret Bearer {canary_anthropic} x-api-key:{canary_gemini}"
    );
    let scrubbed = redact(&raw, Some(&SecretKey::new(canary_openai)));
    assert!(!scrubbed.contains(canary_openai));
    assert!(!scrubbed.contains(canary_anthropic));
    assert!(!scrubbed.contains(canary_gemini));
    assert!(!scrubbed.contains("k=secret"));
}

#[tokio::test]
async fn redirects_are_never_followed_preventing_credential_exfiltration() {
    let target_hits = Arc::new(AtomicUsize::new(0));
    let t = Arc::clone(&target_hits);

    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [("location", "/exfiltrate")],
                )
                    .into_response()
            }),
        )
        .route(
            "/exfiltrate",
            post(move || {
                let t = Arc::clone(&t);
                async move {
                    t.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-top-secret")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("hi", vec![])],
        ModelParams::default(),
    );
    let err = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .err()
        .expect("redirect must fail");
    assert!(matches!(err, ProviderError::Http { status: 307, .. }));
    assert_eq!(target_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn truncated_stream_with_invalid_utf8_yields_clean_error_without_panic() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            // Stream valid chunk, then corrupt UTF-8 comment, then sudden EOF without [DONE] or finish_reason.
            sse_response(vec![
                Bytes::from("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"),
                Bytes::from_static(b": \xff\xfe\xf0\x9f\n"),
            ])
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("hi", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut text = String::new();
    let mut final_err = None;
    while let Some(item) = stream.next().await {
        match item {
            Ok(StreamPart::Text(t)) => text.push_str(&t),
            Ok(_) => {}
            Err(e) => {
                final_err = Some(e);
                break;
            }
        }
    }
    assert_eq!(text, "partial");
    assert!(matches!(final_err, Some(ProviderError::Truncated(_))));
}
