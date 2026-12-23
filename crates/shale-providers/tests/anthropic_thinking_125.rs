//! Wire regression tests for issue #125:
//! - Current Claude models (Opus 4.7/4.8, 5.x, Fable) use `thinking: { type: "adaptive",
//!   display: "summarized" }` + `output_config: { effort }`, never send `budget_tokens` or
//!   `temperature`/`top_p`, and succeed in a single POST without wasting retries.
//! - Legacy extended-thinking models (3.7, 4.0–4.5) keep `thinking: { type: "enabled",
//!   budget_tokens }`, never silently raise explicit `max_tokens < 2048`, and reserve at least
//!   half of `max_tokens` for the visible answer.
//! - Non-thinking legacy models (3.5 and older) omit `thinking` and preserve sampling params.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use shale_core::tree::Message;
use shale_providers::{ChatRequest, StreamPart, build_provider};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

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

fn sse_response(body: &'static str) -> Response {
    let stream = futures::stream::iter(std::iter::once(Ok::<Bytes, std::io::Error>(
        Bytes::from_static(body.as_bytes()),
    )));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn ok_thinking_sse() -> Response {
    sse_response(concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Step 1.\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"Answer.\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    ))
}

fn provider_cfg(base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = base_url;
    cfg
}

fn user_msg(text: &str) -> Message {
    Message::user(ConversationId::new(), None, text)
}

#[tokio::test]
async fn adaptive_models_send_adaptive_thinking_and_output_config_in_single_post() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed.clone());

                // Emulate strict Anthropic API validation for adaptive Claude models.
                if parsed.get("temperature").is_some() || parsed.get("top_p").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"temperature and top_p are not supported for this model"}}"#,
                    )
                        .into_response();
                }
                if parsed
                    .get("thinking")
                    .and_then(|t| t.get("budget_tokens"))
                    .is_some()
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"budget_tokens is not supported; use thinking.type adaptive"}}"#,
                    )
                        .into_response();
                }

                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-adaptive")),
    )
    .expect("build anthropic");

    let cases = [
        ("claude-opus-4-8", ReasoningEffort::High, "high"),
        ("claude-opus-4-7", ReasoningEffort::Medium, "medium"),
        ("claude-opus-5-5", ReasoningEffort::High, "high"),
        ("claude-sonnet-5-5", ReasoningEffort::Low, "low"),
        ("claude-haiku-5-5", ReasoningEffort::Medium, "medium"),
        ("claude-fable-5-2", ReasoningEffort::High, "high"),
    ];

    for (model, effort, expected_effort) in cases {
        let req = ChatRequest::new(
            model,
            vec![user_msg("explain rust lifetimes")],
            ModelParams {
                temperature: Some(0.7),
                top_p: Some(0.9),
                max_tokens: Some(4_096),
                reasoning_effort: Some(effort),
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("single-post stream succeeds");

        let mut reasoning = String::new();
        let mut text = String::new();
        while let Some(part) = stream.next().await {
            match part.expect("stream part") {
                StreamPart::Reasoning(r) => reasoning.push_str(&r),
                StreamPart::Text(t) => text.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(reasoning, "Step 1.", "{model}");
        assert_eq!(text, "Answer.", "{model}");

        let recorded = bodies.lock().await;
        let last = recorded.last().expect("recorded body");
        assert_eq!(
            last["thinking"],
            json!({ "type": "adaptive", "display": "summarized" }),
            "{model}"
        );
        assert_eq!(
            last["output_config"],
            json!({ "effort": expected_effort }),
            "{model}"
        );
        assert!(last.get("temperature").is_none(), "{model}");
        assert!(last.get("top_p").is_none(), "{model}");
        assert_eq!(last["max_tokens"], 4_096, "{model}");
    }

    // Exactly 1 POST per model — zero wasted retries.
    assert_eq!(bodies.lock().await.len(), cases.len());
}

#[tokio::test]
async fn adaptive_models_omit_sampling_params_even_without_reasoning_effort() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-adaptive-no-effort")),
    )
    .expect("build anthropic");

    for model in ["claude-opus-4-8", "claude-opus-5-5", "claude-fable-5-2"] {
        let req = ChatRequest::new(
            model,
            vec![user_msg("hello")],
            ModelParams {
                temperature: Some(0.7),
                top_p: Some(0.95),
                reasoning_effort: None,
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 3);
    for body in recorded.iter() {
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        assert!(body.get("temperature").is_none());
        assert!(body.get("top_p").is_none());
    }
}

#[tokio::test]
async fn budget_models_use_enabled_budget_tokens_and_respect_max_tokens() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-budget")),
    )
    .expect("build anthropic");

    // 1. Default max_tokens with Medium effort on legacy models -> enabled + budget_tokens, no output_config/temperature.
    for model in [
        "claude-sonnet-4-5-20250929",
        "claude-haiku-4-5-20251001",
        "claude-3-7-sonnet-20250219",
    ] {
        let req = ChatRequest::new(
            model,
            vec![user_msg("think")],
            ModelParams {
                temperature: Some(0.7),
                top_p: Some(0.9),
                reasoning_effort: Some(ReasoningEffort::Medium),
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }
    }

    // 2. Explicit max_tokens = 4096 + High effort -> preserves 4096 and caps budget to half (2048).
    let req_tight = ChatRequest::new(
        "claude-sonnet-4-5-20250929",
        vec![user_msg("think tightly")],
        ModelParams {
            max_tokens: Some(4_096),
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req_tight, CancellationToken::new())
        .await
        .expect("tight stream succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    // 3. Explicit max_tokens = 1024 + Low effort -> does NOT silently bump to 2048; omits thinking and keeps temperature.
    let req_small = ChatRequest::new(
        "claude-sonnet-4-5-20250929",
        vec![user_msg("short")],
        ModelParams {
            max_tokens: Some(1_024),
            temperature: Some(0.5),
            reasoning_effort: Some(ReasoningEffort::Low),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req_small, CancellationToken::new())
        .await
        .expect("small max_tokens stream succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 5);

    for idx in 0..3 {
        assert_eq!(
            recorded[idx]["thinking"],
            json!({ "type": "enabled", "budget_tokens": 8_192 })
        );
        assert!(recorded[idx].get("output_config").is_none());
        assert!(recorded[idx].get("temperature").is_none());
        assert!(recorded[idx].get("top_p").is_none());
    }

    // Tight explicit max_tokens = 4096 leaves 2048 tokens for the answer.
    assert_eq!(recorded[3]["max_tokens"], 4_096);
    assert_eq!(
        recorded[3]["thinking"],
        json!({ "type": "enabled", "budget_tokens": 2_048 })
    );
    assert!(recorded[3].get("output_config").is_none());

    // Explicit max_tokens < 2048 is never silently raised.
    assert_eq!(recorded[4]["max_tokens"], 1_024);
    assert!(recorded[4].get("thinking").is_none());
    assert_eq!(recorded[4]["temperature"], 0.5);
}

#[tokio::test]
async fn legacy_non_thinking_model_omits_thinking_and_keeps_sampling_params() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-35")),
    )
    .expect("build anthropic");

    let req = ChatRequest::new(
        "claude-3-5-sonnet-20241022",
        vec![user_msg("hello")],
        ModelParams {
            temperature: Some(0.6),
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].get("thinking").is_none());
    assert!(recorded[0].get("output_config").is_none());
    let temp = recorded[0]["temperature"].as_f64().expect("temperature");
    assert!((temp - 0.6).abs() < 1e-6);
}

#[tokio::test]
async fn adaptive_400_retry_strips_display_and_output_config_before_dropping_thinking() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let attempts = Arc::clone(&attempts_srv);
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed.clone());
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert_eq!(parsed["thinking"]["display"], "summarized");
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking.display is not supported"}}"#,
                        )
                            .into_response()
                    }
                    1 => {
                        assert!(parsed["thinking"].get("display").is_none());
                        assert_eq!(parsed["output_config"]["effort"], "high");
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"output_config.effort is not supported"}}"#,
                        )
                            .into_response()
                    }
                    _ => ok_thinking_sse(),
                }
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-adaptive-retry")),
    )
    .expect("build anthropic");

    let req = ChatRequest::new(
        "claude-opus-4-8",
        vec![user_msg("hello")],
        ModelParams {
            temperature: Some(0.7),
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("3rd attempt succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[2]["thinking"], json!({ "type": "adaptive" }));
    assert!(recorded[2].get("output_config").is_none());
    assert!(recorded[2].get("temperature").is_none());
    assert!(recorded[2].get("top_p").is_none());
}

#[tokio::test]
async fn claude_4_6_preserves_sampling_when_thinking_off_and_uses_adaptive_when_on() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-46")),
    )
    .expect("build anthropic");

    for model in ["claude-opus-4-6", "claude-sonnet-4-6"] {
        // Thinking off: temperature and top_p are preserved.
        let req_off = ChatRequest::new(
            model,
            vec![user_msg("hello")],
            ModelParams {
                temperature: Some(0.65),
                top_p: Some(0.9),
                reasoning_effort: None,
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req_off, CancellationToken::new())
            .await
            .expect("4.6 thinking-off stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }

        // Thinking on: adaptive thinking + output_config.effort, sampling params omitted.
        let req_on = ChatRequest::new(
            model,
            vec![user_msg("think")],
            ModelParams {
                temperature: Some(0.65),
                top_p: Some(0.9),
                reasoning_effort: Some(ReasoningEffort::Medium),
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req_on, CancellationToken::new())
            .await
            .expect("4.6 thinking-on stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 4);

    for idx in [0, 2] {
        assert!(recorded[idx].get("thinking").is_none());
        assert!(recorded[idx].get("output_config").is_none());
        let temp = recorded[idx]["temperature"].as_f64().expect("temperature");
        let top_p = recorded[idx]["top_p"].as_f64().expect("top_p");
        assert!((temp - 0.65).abs() < 1e-6);
        assert!((top_p - 0.9).abs() < 1e-6);
    }

    for idx in [1, 3] {
        assert_eq!(
            recorded[idx]["thinking"],
            json!({ "type": "adaptive", "display": "summarized" })
        );
        assert_eq!(
            recorded[idx]["output_config"],
            json!({ "effort": "medium" })
        );
        assert!(recorded[idx].get("temperature").is_none());
        assert!(recorded[idx].get("top_p").is_none());
    }
}

#[tokio::test]
async fn unknown_or_proxy_model_preserves_sampling_params_and_falls_back_on_400() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);
    let reject_temp = Arc::new(AtomicUsize::new(0));
    let reject_temp_srv = Arc::clone(&reject_temp);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            let reject_temp = Arc::clone(&reject_temp_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed.clone());

                if parsed["model"] == "future-strict-proxy-model"
                    && parsed.get("temperature").is_some()
                    && reject_temp.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"temperature is not supported for this model"}}"#,
                    )
                        .into_response();
                }

                ok_thinking_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-proxy")),
    )
    .expect("build anthropic");

    // 1. Custom / non-claude proxy model preserves temperature and top_p, and omits thinking.
    for model in [
        "my-custom-proxy-model",
        "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
    ] {
        let req = ChatRequest::new(
            model,
            vec![user_msg("hello proxy")],
            ModelParams {
                temperature: Some(0.7),
                top_p: Some(0.85),
                reasoning_effort: Some(ReasoningEffort::High),
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("proxy stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }
    }

    // 2. If an unknown future model rejects temperature with HTTP 400, bounded retry strips it.
    let req_strict = ChatRequest::new(
        "future-strict-proxy-model",
        vec![user_msg("hello future")],
        ModelParams {
            temperature: Some(0.7),
            reasoning_effort: None,
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req_strict, CancellationToken::new())
        .await
        .expect("future model succeeds after 400 retry");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let recorded = bodies.lock().await;
    assert_eq!(recorded.len(), 4);

    for idx in 0..2 {
        assert!(recorded[idx].get("thinking").is_none());
        assert!(recorded[idx].get("output_config").is_none());
        let temp = recorded[idx]["temperature"].as_f64().expect("temperature");
        let top_p = recorded[idx]["top_p"].as_f64().expect("top_p");
        assert!((temp - 0.7).abs() < 1e-6);
        assert!((top_p - 0.85).abs() < 1e-6);
    }

    // First attempt sent temperature; retry stripped it and succeeded.
    assert!(recorded[2].get("temperature").is_some());
    assert!(recorded[3].get("temperature").is_none());
}
