//! Wire and discovery regression tests for issue #126:
//! - Default `max_tokens` for current Claude 5.x/Fable and Opus 4.6-4.8 models uses their
//!   full family output limit (128K) rather than truncating at 8,192 / 16,384 / 32K.
//! - Unknown future Claude models default to a generous limit (64K) and step down cleanly on
//!   HTTP 400 if an upstream proxy has a smaller ceiling.
//! - Discovered `max_output_tokens` from provider model discovery (`/v1/models`, `/models`)
//!   is cached per model id and respected on subsequent Anthropic requests as well as
//!   OpenAI/OpenRouter and Gemini model discovery.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use shale_core::tree::Message;
use shale_providers::{
    AnthropicProvider, ChatRequest, GeminiProvider, LlmProvider, OpenAiProvider, ProviderError,
    StreamPart,
};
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

fn ok_anthropic_sse() -> Response {
    sse_response(concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    ))
}

fn ok_openai_sse() -> Response {
    sse_response(concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    ))
}

fn ok_gemini_sse() -> Response {
    sse_response(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
    )
}

fn user_msg(text: &str) -> Message {
    Message::user(ConversationId::new(), None, text)
}

#[tokio::test]
async fn anthropic_default_max_tokens_uses_family_limits_without_8k_or_16k_truncation() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_anthropic_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-126"))).expect("build anthropic");

    let cases: &[(&str, Option<ReasoningEffort>, u64)] = &[
        ("claude-opus-5-5", Some(ReasoningEffort::High), 128_000),
        ("claude-opus-5", None, 128_000),
        ("claude-sonnet-5-5", Some(ReasoningEffort::Medium), 128_000),
        ("claude-haiku-5-5", None, 128_000),
        ("claude-fable-5-2", Some(ReasoningEffort::High), 128_000),
        ("claude-opus-4-6", Some(ReasoningEffort::Medium), 128_000),
        ("claude-opus-4-7", Some(ReasoningEffort::High), 128_000),
        ("claude-opus-4-8", None, 128_000),
        ("claude-opus-4-5-20251101", None, 64_000),
        ("claude-sonnet-4-5-20250929", None, 64_000),
        ("claude-opus-4-20250514", None, 32_000),
        ("claude-3-5-sonnet-20241022", None, 8_192),
        ("claude-opus-6-0", None, 64_000),
    ];

    for &(model, effort, expected_max_tokens) in cases {
        let req = ChatRequest::new(
            model,
            vec![user_msg("write a long answer")],
            ModelParams {
                max_tokens: None,
                reasoning_effort: effort,
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("stream part");
        }
        let recorded = bodies.lock().await;
        let last = recorded.last().expect("recorded request");
        assert_eq!(
            last["max_tokens"].as_u64(),
            Some(expected_max_tokens),
            "unexpected default max_tokens for {model}"
        );
    }
}

#[tokio::test]
async fn anthropic_list_models_discovered_max_output_drives_stream_chat_max_tokens() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "data": [
                            {
                                "id": "claude-opus-5-5",
                                "display_name": "Claude Opus 5.5",
                                "max_input_tokens": 1_500_000,
                                "max_tokens": 192_000
                            },
                            {
                                "id": "claude-custom-preview",
                                "display_name": "Claude Custom Preview",
                                "max_input_tokens": 500_000,
                                "max_output_tokens": 96_000
                            },
                            {
                                "id": "claude-opus-4-8",
                                "display_name": "Claude Opus 4.8",
                                "max_input_tokens": 0,
                                "max_tokens": 0
                            }
                        ],
                        "has_more": false
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/messages",
            post(move |body: String| {
                let bodies = Arc::clone(&bodies_srv);
                async move {
                    let parsed: Value = serde_json::from_str(&body).expect("valid json");
                    bodies.lock().await.push(parsed);
                    ok_anthropic_sse()
                }
            }),
        );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-disc"))).expect("build anthropic");

    let models = provider.list_models().await.expect("list_models");
    let opus55 = models
        .iter()
        .find(|m| m.id == "claude-opus-5-5")
        .expect("opus 5.5");
    assert_eq!(opus55.context_window, 1_500_000);
    assert_eq!(opus55.max_output_tokens, 192_000);

    let custom = models
        .iter()
        .find(|m| m.id == "claude-custom-preview")
        .expect("custom preview");
    assert_eq!(custom.max_output_tokens, 96_000);

    // Zero limits from server are ignored in favor of family metadata.
    let opus48 = models
        .iter()
        .find(|m| m.id == "claude-opus-4-8")
        .expect("opus 4.8");
    assert_eq!(opus48.context_window, 1_000_000);
    assert_eq!(opus48.max_output_tokens, 128_000);

    assert_eq!(
        provider.discovered_max_output("claude-opus-5-5"),
        Some(192_000)
    );
    assert_eq!(
        provider.discovered_max_output("anthropic/claude-opus-5-5"),
        Some(192_000)
    );
    assert_eq!(
        provider.discovered_max_output("claude-custom-preview"),
        Some(96_000)
    );
    assert_eq!(provider.discovered_max_output("claude-opus-4-8"), None);

    let reqs = [
        ("claude-opus-5-5", None, 192_000u64),
        ("anthropic/claude-opus-5-5", None, 192_000),
        ("claude-custom-preview", None, 96_000),
        ("claude-opus-4-8", None, 128_000),
        // Explicit user max_tokens is always preserved.
        ("claude-opus-5-5", Some(4_096), 4_096),
    ];

    for (model, explicit, expected) in reqs {
        let req = ChatRequest::new(
            model,
            vec![user_msg("hello")],
            ModelParams {
                max_tokens: explicit,
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream succeeds");
        let mut got_text = String::new();
        while let Some(part) = stream.next().await {
            if let StreamPart::Text(t) = part.expect("part") {
                got_text.push_str(&t);
            }
        }
        assert_eq!(got_text, "ok");
        let recorded = bodies.lock().await;
        let last = recorded.last().expect("recorded");
        assert_eq!(last["max_tokens"].as_u64(), Some(expected), "{model}");
    }
}

#[tokio::test]
async fn anthropic_automatic_max_tokens_steps_down_on_400_but_preserves_explicit_limit() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed.clone());
                let max_tokens = parsed["max_tokens"].as_u64().unwrap_or(0);
                if max_tokens > 8_192 {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: exceeds maximum allowed output tokens (8192) for this model"}}"#,
                    )
                        .into_response();
                }
                ok_anthropic_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-step"))).expect("build anthropic");

    // Unset max_tokens on an unknown proxy model starts at 64K and steps down to 8,192.
    let req = ChatRequest::new(
        "claude-custom-legacy",
        vec![user_msg("hi")],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("step-down succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let attempted: Vec<u64> = bodies
        .lock()
        .await
        .iter()
        .filter_map(|b| b["max_tokens"].as_u64())
        .collect();
    assert_eq!(attempted, vec![64_000, 16_384, 8_192]);

    // Explicit max_tokens is NOT silently stepped down.
    let explicit_req = ChatRequest::new(
        "claude-custom-legacy",
        vec![user_msg("hi")],
        ModelParams {
            max_tokens: Some(64_000),
            ..ModelParams::default()
        },
    );
    let err = provider
        .stream_chat(explicit_req, CancellationToken::new())
        .await
        .err()
        .expect("explicit over-limit max_tokens must return 400");
    assert!(matches!(err, ProviderError::Http { status: 400, .. }));
}

#[tokio::test]
async fn openai_and_openrouter_discover_and_respect_output_limits() {
    let openai_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let openai_bodies_srv = Arc::clone(&openai_bodies);

    let openai_app = Router::new()
        .route(
            "/v1/models",
            get(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "data": [
                            { "id": "gpt-6.2-sol", "max_completion_tokens": 160_000, "context_window": 1_200_000 },
                            { "id": "gpt-5" },
                            { "id": "o3" }
                        ]
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |body: String| {
                let bodies = Arc::clone(&openai_bodies_srv);
                async move {
                    let parsed: Value = serde_json::from_str(&body).expect("valid json");
                    bodies.lock().await.push(parsed);
                    ok_openai_sse()
                }
            }),
        );

    let openai_base = spawn_mock(openai_app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = format!("{openai_base}/v1");
    let provider =
        OpenAiProvider::new(&cfg, Some(SecretKey::new("sk-openai-126"))).expect("build openai");

    let models = provider.list_models().await.expect("list_models");
    let gpt6 = models.iter().find(|m| m.id == "gpt-6.2-sol").expect("gpt6");
    assert_eq!(gpt6.max_output_tokens, 160_000);
    assert_eq!(gpt6.context_window, 1_200_000);
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "gpt-5")
            .expect("gpt-5")
            .max_output_tokens,
        128_000
    );
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "o3")
            .expect("o3")
            .max_output_tokens,
        100_000
    );

    // When max_tokens is None, OpenAI omits max_completion_tokens so the server uses full capacity.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new("gpt-6.2-sol", vec![user_msg("hi")], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .expect("openai stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    // Explicit max_tokens is forwarded as max_completion_tokens for reasoning families.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "gpt-6.2-sol",
                vec![user_msg("hi")],
                ModelParams {
                    max_tokens: Some(32_000),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("openai stream explicit");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    {
        let recorded = openai_bodies.lock().await;
        assert!(recorded[0].get("max_completion_tokens").is_none());
        assert!(recorded[0].get("max_tokens").is_none());
        assert_eq!(recorded[1]["max_completion_tokens"].as_u64(), Some(32_000));
    }

    // OpenRouter discovery respects top_provider.max_completion_tokens and falls back to family limits (not 16K).
    let or_app = Router::new().route(
        "/api/v1/models",
        get(|| async {
            (
                StatusCode::OK,
                [("content-type", "application/json")],
                json!({
                    "data": [
                        {
                            "id": "anthropic/claude-opus-5-5",
                            "name": "Claude Opus 5.5",
                            "context_length": 1_000_000,
                            "top_provider": { "max_completion_tokens": 128_000 }
                        },
                        {
                            "id": "anthropic/claude-fable-5-2",
                            "name": "Claude Fable 5.2",
                            "context_length": 1_000_000
                        },
                        {
                            "id": "google/gemini-4-carbon",
                            "name": "Gemini 4 Carbon",
                            "context_length": 1_048_576
                        }
                    ]
                })
                .to_string(),
            )
        }),
    );
    let or_base = spawn_mock(or_app).await;
    let mut or_cfg = ProviderConfig::for_kind(ProviderKind::OpenRouter);
    or_cfg.base_url = format!("{or_base}/api/v1");
    let or_provider = OpenAiProvider::new(&or_cfg, None).expect("build openrouter");
    let or_models = or_provider.list_models().await.expect("openrouter models");
    assert_eq!(
        or_models
            .iter()
            .find(|m| m.id == "anthropic/claude-opus-5-5")
            .expect("opus")
            .max_output_tokens,
        128_000
    );
    assert_eq!(
        or_models
            .iter()
            .find(|m| m.id == "anthropic/claude-fable-5-2")
            .expect("fable")
            .max_output_tokens,
        128_000
    );
    assert_eq!(
        or_models
            .iter()
            .find(|m| m.id == "google/gemini-4-carbon")
            .expect("gemini")
            .max_output_tokens,
        65_536
    );
}

#[tokio::test]
async fn gemini_discovers_output_limits_and_omits_default_cap() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new()
        .route(
            "/v1beta/models",
            get(|| async {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    json!({
                        "models": [
                            {
                                "name": "models/gemini-4-carbon",
                                "displayName": "Gemini 4 Carbon",
                                "inputTokenLimit": 1_048_576,
                                "outputTokenLimit": 131_072,
                                "supportedGenerationMethods": ["generateContent"]
                            },
                            {
                                "name": "models/gemini-3-pro",
                                "displayName": "Gemini 3 Pro",
                                "inputTokenLimit": 1_048_576,
                                "supportedGenerationMethods": ["generateContent"]
                            },
                            {
                                "name": "models/gemini-2.0-flash",
                                "displayName": "Gemini 2.0 Flash",
                                "inputTokenLimit": 1_048_576,
                                "outputTokenLimit": 0,
                                "supportedGenerationMethods": ["generateContent"]
                            }
                        ]
                    })
                    .to_string(),
                )
            }),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(move |body: String| {
                let bodies = Arc::clone(&bodies_srv);
                async move {
                    let parsed: Value = serde_json::from_str(&body).expect("valid json");
                    bodies.lock().await.push(parsed);
                    ok_gemini_sse()
                }
            }),
        );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Google);
    cfg.base_url = format!("{base}/v1beta");
    let provider =
        GeminiProvider::new(&cfg, Some(SecretKey::new("AIza-gemini-126"))).expect("build gemini");

    let models = provider.list_models().await.expect("list_models");
    let g4 = models
        .iter()
        .find(|m| m.id == "gemini-4-carbon")
        .expect("gemini-4-carbon");
    assert_eq!(g4.max_output_tokens, 131_072);

    let g3 = models
        .iter()
        .find(|m| m.id == "gemini-3-pro")
        .expect("gemini-3-pro");
    assert_eq!(g3.max_output_tokens, 65_536);

    let g2 = models
        .iter()
        .find(|m| m.id == "gemini-2.0-flash")
        .expect("gemini-2.0-flash");
    assert_eq!(g2.max_output_tokens, 8_192);

    // When max_tokens is None, Gemini omits maxOutputTokens so the server uses full capacity.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-4-carbon",
                vec![user_msg("hi")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("gemini stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    // Explicit max_tokens is forwarded as generationConfig.maxOutputTokens.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-4-carbon",
                vec![user_msg("hi")],
                ModelParams {
                    max_tokens: Some(32_768),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("gemini stream explicit");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let recorded = bodies.lock().await;
    assert!(
        recorded[0]
            .get("generationConfig")
            .and_then(|gc| gc.get("maxOutputTokens"))
            .is_none()
    );
    assert_eq!(
        recorded[1]["generationConfig"]["maxOutputTokens"].as_u64(),
        Some(32_768)
    );
}

#[tokio::test]
async fn anthropic_chat_request_discovered_max_output_applies_on_fresh_provider_instance() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed);
                ok_anthropic_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    // Fresh provider instance that has NEVER called list_models().
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-fresh"))).expect("build");

    let cases: &[(&str, Option<u32>, Option<u32>, u64)] = &[
        // Request-carried discovered limit drives default max_tokens.
        ("claude-custom-preview", Some(96_000), None, 96_000),
        // Zero is treated as unknown and falls back to family metadata.
        ("claude-opus-5-5", Some(0), None, 128_000),
        // Explicit user max_tokens always wins over discovered limit.
        ("claude-custom-preview", Some(96_000), Some(8_192), 8_192),
    ];

    for &(model, discovered, explicit, expected) in cases {
        let req = ChatRequest::new(
            model,
            vec![user_msg("hello")],
            ModelParams {
                max_tokens: explicit,
                ..ModelParams::default()
            },
        )
        .with_discovered_max_output_tokens(discovered);
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream succeeds");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }
        let recorded = bodies.lock().await;
        let last = recorded.last().expect("recorded");
        assert_eq!(last["max_tokens"].as_u64(), Some(expected), "{model}");
    }
}

#[tokio::test]
async fn anthropic_400_parses_reported_max_tokens_limit_and_combines_with_sampling_drop() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies.lock().await.push(parsed.clone());
                let model = parsed["model"].as_str().unwrap_or("");
                let max_tokens = parsed["max_tokens"].as_u64().unwrap_or(0);
                let has_temp = parsed.get("temperature").is_some();

                match model {
                    "claude-opus-5-5" => {
                        if has_temp && max_tokens > 64_000 {
                            return (
                                StatusCode::BAD_REQUEST,
                                r#"{"type":"error","error":{"type":"invalid_request_error","message":"temperature is not supported for this model; max_tokens: 128000 > 64000, which is the maximum allowed number of output tokens for claude-opus-5-5"}}"#,
                            )
                                .into_response();
                        }
                        if max_tokens > 64_000 {
                            return (
                                StatusCode::BAD_REQUEST,
                                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 128000 > 64000, which is the maximum allowed number of output tokens for claude-opus-5-5"}}"#,
                            )
                                .into_response();
                        }
                    }
                    "claude-custom-32k" => {
                        if has_temp && max_tokens > 32_000 {
                            return (
                                StatusCode::BAD_REQUEST,
                                r#"{"type":"error","error":{"type":"invalid_request_error","message":"temperature is not supported for this model; max_tokens: 64000 > 32000, which is the maximum allowed number of output tokens for claude-custom-32k"}}"#,
                            )
                                .into_response();
                        }
                        if max_tokens > 32_000 {
                            return (
                                StatusCode::BAD_REQUEST,
                                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 64000 > 32000, which is the maximum allowed number of output tokens for claude-custom-32k"}}"#,
                            )
                                .into_response();
                        }
                    }
                    _ => {}
                }
                ok_anthropic_sse()
            }
        }),
    );

    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-hint"))).expect("build");

    // Case 1: 128K default rejected with "> 64000" -> lands directly on 64,000 (not 16,384).
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "claude-opus-5-5",
                vec![user_msg("hi")],
                ModelParams {
                    temperature: None,
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("reported 64k clamp succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }
    {
        let recorded = bodies.lock().await;
        let attempted: Vec<u64> = recorded
            .iter()
            .filter_map(|b| b["max_tokens"].as_u64())
            .collect();
        assert_eq!(attempted, vec![128_000, 64_000]);
    }
    bodies.lock().await.clear();

    // Case 2: Unknown model (64K default) rejected with "> 32000" -> lands directly on 32,000.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "claude-custom-32k",
                vec![user_msg("hi")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("reported 32k clamp succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }
    {
        let recorded = bodies.lock().await;
        let attempted: Vec<u64> = recorded
            .iter()
            .filter_map(|b| b["max_tokens"].as_u64())
            .collect();
        assert_eq!(attempted, vec![64_000, 32_000]);
    }
    bodies.lock().await.clear();

    // Case 3: Combined temperature + max_tokens 400 resolves in a single retry.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "claude-custom-32k",
                vec![user_msg("hi")],
                ModelParams {
                    temperature: Some(0.7),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("combined drop + clamp succeeds");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }
    {
        let recorded = bodies.lock().await;
        assert_eq!(recorded.len(), 2, "must resolve in a single retry");
        assert_eq!(recorded[0]["max_tokens"].as_u64(), Some(64_000));
        assert!(recorded[0].get("temperature").is_some());
        assert_eq!(recorded[1]["max_tokens"].as_u64(), Some(32_000));
        assert!(recorded[1].get("temperature").is_none());
    }
}
