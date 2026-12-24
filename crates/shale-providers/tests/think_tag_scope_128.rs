//! Regression wire tests for issue #128: inline `<think>` splitting must not
//! run on standard OpenAI / non-think-tag cloud models, and when enabled for
//! local runtimes or known think-tag reasoning models it must only match a
//! leading `<think>` tag at the start of the response, or a lone `</think>` that
//! ends reasoning whose opening tag is in the chat template (issue #447).

#![allow(clippy::expect_used, clippy::unwrap_used)]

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
    let provider = build_provider(&provider_cfg(kind, base_url), api_key).expect("build provider");
    let req = ChatRequest::new(
        model,
        vec![Message::user(
            ConversationId::new(),
            None,
            "how do DeepSeek models format reasoning?",
        )],
        ModelParams::default(),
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
            StreamPart::TextWasReasoning => {
                assert!(reasoning.is_empty(), "sent once, before any reasoning");
                reasoning = std::mem::take(&mut text);
            }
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
            "/implicit/v1/chat/completions",
            post(|| async {
                sse_chunks(&["step 1\nst", "ep 2\n</th", "ink>", "\n\nFinal answer"])
            }),
        )
        .route(
            "/mention/v1/chat/completions",
            post(|| async {
                sse_chunks(&["Example:\n```\nstep 1\n</th", "ink>\n```\nand `</think>`."])
            }),
        );
    let base = spawn_mock(app).await;
    for (kind, model) in [
        (
            ProviderKind::OpenAiCompatible,
            "Qwen/Qwen3-235B-A22B-Thinking-2507",
        ),
        (
            ProviderKind::OpenAiCompatible,
            "deepseek-ai/DeepSeek-R1-0528",
        ),
        (ProviderKind::LmStudio, "qwen3-4b-thinking-2507"),
        (ProviderKind::OpenAiCompatible, "MiniMaxAI/MiniMax-M2"),
        // These need no reasoning level, although their names do not say whether
        // reasoning is on.
        (ProviderKind::OpenAiCompatible, "zai-org/GLM-4.7"),
        (ProviderKind::Ollama, "qwen3:8b"),
        (ProviderKind::OpenAiCompatible, "prod-reasoner"),
        (ProviderKind::OpenRouter, "deepseek/deepseek-r1-0528"),
    ] {
        let key = (kind == ProviderKind::OpenRouter).then(|| SecretKey::new("sk-or-test"));
        // Ollama's base URL has no version segment.
        let version = if kind == ProviderKind::Ollama {
            ""
        } else {
            "/v1"
        };
        let (text, reasoning, finish) = run_stream(
            kind,
            format!("{base}/implicit{version}"),
            key.clone(),
            model,
        )
        .await;
        assert_eq!(reasoning, "step 1\nstep 2\n", "{model}");
        assert_eq!(text, "Final answer", "{model}");
        assert_eq!(finish, Some(FinishReason::Stop));

        let (text, reasoning, _) =
            run_stream(kind, format!("{base}/mention{version}"), key, model).await;
        assert!(reasoning.is_empty(), "{model} must keep a literal </think>");
        assert_eq!(
            text,
            "Example:\n```\nstep 1\n</think>\n```\nand `</think>`."
        );
    }
}

/// Text streams at once for every model, whether or not it turns out to be
/// reasoning, and none of it is lost when the stream fails or is stopped.
#[tokio::test]
async fn text_streams_at_once_and_survives_errors_and_stop() {
    let chunk = |content: &str| {
        let payload = json!({ "choices": [{ "index": 0, "delta": { "content": content } }] });
        Ok::<_, std::io::Error>(Bytes::from(format!("data: {payload}\n\n")))
    };
    let respond = |frames: Vec<Result<Bytes, std::io::Error>>, stays_open: bool| {
        let frames = futures::stream::iter(frames);
        let body = if stays_open {
            Body::from_stream(frames.chain(futures::stream::pending()))
        } else {
            Body::from_stream(frames)
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(body)
            .expect("sse response")
    };
    let text = |text: &str| StreamPart::Text(text.into());

    for (tail, expected_tail) in [
        // No answer follows the tag, so the text before it stays the answer.
        ("</think>", text("</think>")),
        ("</think>\n\n", text("</think>\n\n")),
        ("</thi", text("</thi")),
    ] {
        for is_stopped in [false, true] {
            let mut frames = vec![chunk("Partial "), chunk("text."), chunk(tail)];
            if !is_stopped {
                frames.push(Ok(Bytes::from_static(
                    b"data: {\"error\":{\"message\":\"overloaded\"}}\n\n",
                )));
            }
            let frames = std::sync::Arc::new(std::sync::Mutex::new(Some(frames)));
            let app = Router::new().route(
                "/v1/chat/completions",
                post(move || {
                    let frames = frames.lock().expect("lock").take().expect("one request");
                    let response = respond(frames, is_stopped);
                    async move { response }
                }),
            );
            let base = spawn_mock(app).await;
            let provider = build_provider(
                &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/v1")),
                None,
            )
            .expect("build provider");
            let req = ChatRequest::new(
                "deepseek-r1-0528",
                vec![Message::user(ConversationId::new(), None, "hi")],
                ModelParams::default(),
            );
            let cancel = CancellationToken::new();
            let mut stream = provider
                .stream_chat(req, cancel.clone())
                .await
                .expect("stream chat");
            for expected in ["Partial ", "text."] {
                let part = stream.next().await.expect("part").expect("no error yet");
                assert_eq!(part, text(expected));
            }
            if is_stopped {
                // Let the held-back tail arrive before stopping.
                let wait = std::time::Duration::from_millis(300);
                assert!(tokio::time::timeout(wait, stream.next()).await.is_err());
                cancel.cancel();
            }
            let part = stream.next().await.expect("part").expect("tail first");
            assert_eq!(part, expected_tail, "stopped={is_stopped}");
            assert!(stream.next().await.expect("error item").is_err());
            assert!(stream.next().await.is_none());
        }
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
