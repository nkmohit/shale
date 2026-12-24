//! Regression wire tests for issue #128: inline `<think>` splitting must not
//! run on standard OpenAI / non-think-tag cloud models, and when enabled for
//! local runtimes or known think-tag reasoning models it must only match a
//! leading `<think>` tag at the start of the response. Reasoning models may also
//! omit that tag when the chat template injects it (issue #447).

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::json;
use shale_core::ids::ConversationId;
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use shale_core::tree::Message;
use shale_providers::{ChatRequest, FinishReason, StreamPart, build_provider};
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

fn sse_chunks(deltas: &[&str]) -> Response {
    let mut frames: Vec<Result<Bytes, std::io::Error>> = deltas
        .iter()
        .map(|content| {
            let payload = json!({
                "choices": [{
                    "index": 0,
                    "delta": { "content": content }
                }]
            });
            Ok(Bytes::from(format!("data: {payload}\n\n")))
        })
        .collect();
    frames.push(Ok(Bytes::from_static(
        b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    )));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(futures::stream::iter(frames)))
        .expect("sse response")
}

fn provider_cfg(kind: ProviderKind, base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg
}

async fn run_stream(
    kind: ProviderKind,
    base_url: String,
    api_key: Option<SecretKey>,
    model: &str,
) -> (String, String, Option<FinishReason>) {
    run_stream_with(kind, base_url, api_key, model, ModelParams::default()).await
}

async fn run_stream_with(
    kind: ProviderKind,
    base_url: String,
    api_key: Option<SecretKey>,
    model: &str,
    params: ModelParams,
) -> (String, String, Option<FinishReason>) {
    let provider = build_provider(&provider_cfg(kind, base_url), api_key).expect("build provider");
    let req = ChatRequest::new(
        model,
        vec![Message::user(
            ConversationId::new(),
            None,
            "how do DeepSeek models format reasoning?",
        )],
        params,
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream chat");
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut finish = None;
    while let Some(part) = stream.next().await {
        match part.expect("stream part ok") {
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Reasoning(r) => reasoning.push_str(&r),
            StreamPart::Finish(f) => finish = Some(f),
            _ => {}
        }
    }
    (text, reasoning, finish)
}

#[tokio::test]
async fn openai_preserves_literal_think_tags_in_prose_code_and_start() {
    let app = Router::new()
        .route(
            "/prose/chat/completions",
            post(|| async {
                sse_chunks(&[
                    "DeepSeek wraps chain of thought in <th",
                    "ink>...</think> tags.\n```xml\n<think>\nstep 1\n</think>\n```",
                ])
            }),
        )
        .route(
            "/leading/chat/completions",
            post(|| async { sse_chunks(&["<think>literal tag at start</think>"]) }),
        );

    let base = spawn_mock(app).await;
    for model in ["gpt-4.1", "o3"] {
        let (text, reasoning, finish) = run_stream(
            ProviderKind::OpenAi,
            format!("{base}/prose"),
            Some(SecretKey::new("sk-test")),
            model,
        )
        .await;
        assert_eq!(
            text,
            "DeepSeek wraps chain of thought in <think>...</think> tags.\n```xml\n<think>\nstep 1\n</think>\n```"
        );
        assert!(reasoning.is_empty(), "{model} must not emit reasoning");
        assert_eq!(finish, Some(FinishReason::Stop));

        let (text, reasoning, finish) = run_stream(
            ProviderKind::OpenAi,
            format!("{base}/leading"),
            Some(SecretKey::new("sk-test")),
            model,
        )
        .await;
        assert_eq!(text, "<think>literal tag at start</think>");
        assert!(
            reasoning.is_empty(),
            "{model} must not split leading <think>"
        );
        assert_eq!(finish, Some(FinishReason::Stop));
    }
}

#[tokio::test]
async fn openrouter_non_think_models_preserve_literal_think_tags() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_chunks(&["<think>not hidden</think>\nAnd mid-response <think>unclosed"])
        }),
    );

    let base = spawn_mock(app).await;
    for model in [
        "openai/gpt-4.1",
        "anthropic/claude-sonnet-4",
        "anthropic/claude-3.7-sonnet:thinking",
        "google/gemini-2.5-pro",
        "google/gemini-2.0-flash-thinking-exp",
        "meta-llama/llama-3.3-70b-instruct",
    ] {
        let (text, reasoning, finish) = run_stream(
            ProviderKind::OpenRouter,
            format!("{base}/v1"),
            Some(SecretKey::new("sk-or-test")),
            model,
        )
        .await;
        assert_eq!(
            text,
            "<think>not hidden</think>\nAnd mid-response <think>unclosed"
        );
        assert!(
            reasoning.is_empty(),
            "{model} must not split inline <think>"
        );
        assert_eq!(finish, Some(FinishReason::Stop));
    }
}

#[tokio::test]
async fn openrouter_and_compat_reasoning_models_split_leading_think_only() {
    let app = Router::new()
        .route(
            "/leading/chat/completions",
            post(|| async {
                sse_chunks(&[
                    "  \n<th",
                    "ink>\nAnalyze question.\n</th",
                    "ink>\n\nUse <think>example</think> in XML.",
                ])
            }),
        )
        .route(
            "/mid/chat/completions",
            post(|| async {
                sse_chunks(&["Here is a sample:\n```xml\n<think>\nreasoning\n</think>\n```"])
            }),
        );

    let base = spawn_mock(app).await;
    for (kind, key, model) in [
        (
            ProviderKind::OpenRouter,
            Some(SecretKey::new("sk-or-test")),
            "deepseek/deepseek-r1",
        ),
        (
            ProviderKind::OpenRouter,
            Some(SecretKey::new("sk-or-test")),
            "qwen/qwq-32b",
        ),
        (
            ProviderKind::OpenAiCompatible,
            None,
            "deepseek-r1-distill-qwen-32b",
        ),
        // Self-hosted vLLM/llama.cpp/TGI custom model aliases and non-allowlisted
        // reasoning families must still split leading `<think>` while preserving
        // mid-response literal `<think>` in prose and code blocks.
        (ProviderKind::OpenAiCompatible, None, "prod-reasoner"),
        (ProviderKind::OpenAiCompatible, None, "my-custom-alias"),
        (ProviderKind::OpenAiCompatible, None, "glm-z1-32b"),
        (ProviderKind::OpenAiCompatible, None, "minimax-m1"),
        (ProviderKind::OpenAiCompatible, None, "phi-4-reasoning"),
        (
            ProviderKind::OpenAiCompatible,
            None,
            "nemotron-49b-reasoning",
        ),
    ] {
        let (text, reasoning, finish) =
            run_stream(kind, format!("{base}/leading"), key.clone(), model).await;
        assert_eq!(reasoning, "Analyze question.\n", "{model}");
        assert_eq!(text, "Use <think>example</think> in XML.", "{model}");
        assert_eq!(finish, Some(FinishReason::Stop));

        let (text, reasoning, finish) = run_stream(kind, format!("{base}/mid"), key, model).await;
        assert!(
            reasoning.is_empty(),
            "{model} mid-response <think> must stay text"
        );
        assert_eq!(
            text,
            "Here is a sample:\n```xml\n<think>\nreasoning\n</think>\n```"
        );
        assert_eq!(finish, Some(FinishReason::Stop));
    }
}

#[tokio::test]
async fn local_runtimes_split_leading_think_and_preserve_mid_response_think() {
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(|| async {
                sse_chunks(&[
                    "<think>\nlocal thought\n</think>\n\nMention <think>literally</think>.",
                ])
            }),
        )
        .route(
            "/mid/v1/chat/completions",
            post(|| async { sse_chunks(&["Answer explaining <think>tags</think> in prose."]) }),
        );

    let base = spawn_mock(app).await;
    for (kind, leading_url, mid_url, model) in [
        (
            ProviderKind::Ollama,
            base.clone(),
            format!("{base}/mid"),
            "deepseek-r1:8b",
        ),
        (
            ProviderKind::LmStudio,
            format!("{base}/v1"),
            format!("{base}/mid/v1"),
            "local-custom-model",
        ),
    ] {
        let (text, reasoning, finish) = run_stream(kind, leading_url, None, model).await;
        assert_eq!(reasoning, "local thought\n", "{kind:?}");
        assert_eq!(text, "Mention <think>literally</think>.", "{kind:?}");
        assert_eq!(finish, Some(FinishReason::Stop));

        let (text, reasoning, finish) = run_stream(kind, mid_url, None, model).await;
        assert!(
            reasoning.is_empty(),
            "{kind:?} mid-response <think> must stay text"
        );
        assert_eq!(text, "Answer explaining <think>tags</think> in prose.");
        assert_eq!(finish, Some(FinishReason::Stop));
    }
}

#[tokio::test]
async fn reasoning_with_only_a_closing_think_tag_is_split() {
    let app = Router::new()
        .route(
            "/implicit/chat/completions",
            post(|| async {
                sse_chunks(&["step 1\nst", "ep 2\n</th", "ink>", "\n\nFinal answer"])
            }),
        )
        .route(
            "/mention/chat/completions",
            post(|| async {
                sse_chunks(&["Example:\n```\nstep 1\n</th", "ink>\n```\nand `</think>`."])
            }),
        );
    let base = spawn_mock(app).await;
    let with_effort = ModelParams {
        reasoning_effort: Some(ReasoningEffort::Medium),
        ..ModelParams::default()
    };

    for (kind, model, params) in [
        (
            ProviderKind::OpenAiCompatible,
            "Qwen/Qwen3-235B-A22B-Thinking-2507",
            ModelParams::default(),
        ),
        (
            ProviderKind::OpenAiCompatible,
            "deepseek-ai/DeepSeek-R1-0528",
            ModelParams::default(),
        ),
        (
            ProviderKind::LmStudio,
            "qwen3-4b-thinking-2507",
            ModelParams::default(),
        ),
        (
            ProviderKind::OpenAiCompatible,
            "MiniMaxAI/MiniMax-M2",
            ModelParams::default(),
        ),
        // Reasoning can be switched off for this one, so it needs the setting.
        (
            ProviderKind::OpenAiCompatible,
            "zai-org/GLM-4.7",
            with_effort.clone(),
        ),
        // A custom served alias opts in through the reasoning effort setting.
        (ProviderKind::OpenAiCompatible, "prod-reasoner", with_effort),
    ] {
        let (text, reasoning, finish) = run_stream_with(
            kind,
            format!("{base}/implicit"),
            None,
            model,
            params.clone(),
        )
        .await;
        assert_eq!(reasoning, "step 1\nstep 2\n", "{model}");
        assert_eq!(text, "Final answer", "{model}");
        assert_eq!(finish, Some(FinishReason::Stop));

        let (text, reasoning, _) =
            run_stream_with(kind, format!("{base}/mention"), None, model, params).await;
        assert!(reasoning.is_empty(), "{model} must keep a literal </think>");
        assert_eq!(
            text,
            "Example:\n```\nstep 1\n</think>\n```\nand `</think>`."
        );
    }
}

/// Holding text back for a possible `</think>` must not delay models that are
/// not expected to reason, and must not lose text when the stream fails.
#[tokio::test]
async fn held_back_text_is_limited_to_reasoning_models_and_survives_errors() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let frames: Vec<Result<Bytes, std::io::Error>> = vec![
                Ok(Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Partial \"}}]}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"}}]}\n\n",
                )),
                Ok(Bytes::from_static(
                    b"data: {\"error\":{\"message\":\"overloaded\"}}\n\n",
                )),
            ];
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(futures::stream::iter(frames)))
                .expect("sse response")
        }),
    );
    let base = spawn_mock(app).await;

    let compat = ProviderKind::OpenAiCompatible;
    for (kind, model, reasoning_effort, is_held) in [
        (compat, "llama3.2", None, false),
        (compat, "llama3.2", Some(ReasoningEffort::Medium), false),
        (compat, "qwen3-coder:30b", None, false),
        (compat, "qwen3:8b", None, false),
        (compat, "zai-org/GLM-4.7", None, false),
        (compat, "deepseek-r1-0528", None, true),
        // OpenRouter returns reasoning in its own field, so it never holds text.
        (
            ProviderKind::OpenRouter,
            "qwen/qwen3-235b-a22b-2507",
            None,
            false,
        ),
        (
            ProviderKind::OpenRouter,
            "deepseek/deepseek-r1-0528",
            Some(ReasoningEffort::Medium),
            false,
        ),
    ] {
        let expected_parts = if is_held {
            vec!["Partial answer"]
        } else {
            vec!["Partial ", "answer"]
        };
        let provider = build_provider(
            &provider_cfg(kind, format!("{base}/v1")),
            (kind == ProviderKind::OpenRouter).then(|| SecretKey::new("sk-or-test")),
        )
        .expect("build provider");
        let req = ChatRequest::new(
            model,
            vec![Message::user(ConversationId::new(), None, "hi")],
            ModelParams {
                reasoning_effort,
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream chat");
        let mut parts = Vec::new();
        let mut failed = false;
        let mut reported_start = false;
        while let Some(part) = stream.next().await {
            match part {
                Ok(StreamPart::OutputStarted) => {
                    assert!(parts.is_empty() && !reported_start, "{model}");
                    reported_start = true;
                }
                Ok(StreamPart::Text(t)) => parts.push(t),
                Ok(other) => panic!("{model}: unexpected part {other:?}"),
                Err(_) => failed = true,
            }
        }
        assert_eq!(parts, expected_parts, "{model}");
        assert_eq!(reported_start, is_held, "{model}");
        assert!(failed, "{model} must still report the stream error");
    }
}

/// A reasoning level that the server rejects must not hold back the answer of
/// the retried request.
#[tokio::test]
async fn rejected_reasoning_level_does_not_hold_text_back() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<serde_json::Value>| async move {
            if body.get("reasoning_effort").is_some() {
                return Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"error":{"message":"`reasoning_effort` is not supported"}}"#,
                    ))
                    .expect("error response");
            }
            sse_chunks(&["Partial ", "answer"])
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/v1")),
        None,
    )
    .expect("build provider");
    // An unrecognized name, so only the level could hold the text back.
    let req = ChatRequest::new(
        "prod-chat",
        vec![Message::user(ConversationId::new(), None, "hi")],
        ModelParams {
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..ModelParams::default()
        },
    );
    let parts: Vec<StreamPart> = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("retry without the level succeeds")
        .map(|part| part.expect("stream part ok"))
        .collect()
        .await;
    assert_eq!(
        parts,
        [
            StreamPart::Text("Partial ".into()),
            StreamPart::Text("answer".into()),
            StreamPart::Finish(FinishReason::Stop),
        ]
    );
}
