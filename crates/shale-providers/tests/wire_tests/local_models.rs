//! Local runtimes: reported model capabilities, refused tools (#567) and minimized reasoning (#569).

use shale_providers::{LocalProbeKind, LocalRuntimeTarget, discover_local_runtimes_at};

use super::*;

type Bodies = Arc<Mutex<Vec<Value>>>;

/// Serves `/v1/chat/completions`. A request for which `refusal` returns a message gets HTTP 400.
async fn spawn_chat_mock(refusal: fn(&Value) -> Option<&'static str>) -> (String, Bodies) {
    let bodies = Bodies::default();
    let recorded = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let recorded = Arc::clone(&recorded);
            async move {
                let body: Value = serde_json::from_str(&body).expect("json");
                let refused = refusal(&body);
                recorded.lock().await.push(body);
                if let Some(message) = refused {
                    let error = json!({ "error": { "message": message } });
                    return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
                }
                sse_response(vec![Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )])
            }
        }),
    );
    (spawn_mock(app).await, bodies)
}

fn tool_spec() -> McpToolSpec {
    McpToolSpec {
        server_id: "fs".into(),
        name: "read_file".into(),
        description: "Read file".into(),
        input_schema: json!({ "type": "object" }),
        ..McpToolSpec::default()
    }
}

async fn send(kind: ProviderKind, base: &str, req: ChatRequest) -> Result<(), ProviderError> {
    let provider = build_provider(
        &provider_cfg(kind, format!("{base}/v1")),
        Some(SecretKey::new("test-key")),
    )
    .expect("build provider");
    provider
        .stream_chat(req, CancellationToken::new())
        .await
        .map(drop)
}

fn request(model: &str) -> ChatRequest {
    ChatRequest::new(model, vec![sample_user_msg("hi")], ModelParams::default())
}

#[tokio::test]
async fn refused_tools_are_dropped_and_reported() {
    let (base, bodies) = spawn_chat_mock(|body| {
        body.get("tools")
            .map(|_| "registry.ollama.ai/library/gemma3:latest does not support tools")
    })
    .await;
    let req = request("gemma3:latest").with_tools(vec![tool_spec()]);

    send(ProviderKind::Ollama, &base, req.clone())
        .await
        .expect("the retry without tools succeeds");

    assert!(req.tools_were_rejected());
    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("tools").is_some());
    assert!(bodies[1].get("tools").is_none());
}

#[tokio::test]
async fn hosted_tool_refusals_are_recognized() {
    async fn assert_recognized(refusal: fn(&Value) -> Option<&'static str>) {
        let (base, bodies) = spawn_chat_mock(refusal).await;
        let req = request("some-model").with_tools(vec![tool_spec()]);
        send(ProviderKind::OpenAiCompatible, &base, req.clone())
            .await
            .expect("the retry without tools succeeds");
        assert!(req.tools_were_rejected());
        assert_eq!(bodies.lock().await.len(), 2);
    }
    // Perplexity, Groq and SiliconFlow.
    assert_recognized(|body| {
        body.get("tools")
            .map(|_| "Tool calling is not supported for this model")
    })
    .await;
    assert_recognized(|body| {
        body.get("tools")
            .map(|_| "`tool calling` is not supported with this model")
    })
    .await;
    assert_recognized(|body| {
        body.get("tools")
            .map(|_| "Function call is not supported for this model.")
    })
    .await;
}

#[tokio::test]
async fn a_repeated_tool_refusal_is_reported_instead_of_retried_forever() {
    let (base, bodies) = spawn_chat_mock(|_| Some("gemma3 does not support tools")).await;
    let req = request("gemma3").with_tools(vec![tool_spec()]);

    let error = send(ProviderKind::Ollama, &base, req).await.unwrap_err();

    assert!(matches!(error, ProviderError::Http { status: 400, .. }));
    assert_eq!(bodies.lock().await.len(), 2);
}

#[tokio::test]
async fn minimized_reasoning_uses_the_lowest_level_the_server_accepts() {
    async fn efforts(
        kind: ProviderKind,
        req: ChatRequest,
        refusal: fn(&Value) -> Option<&'static str>,
    ) -> Vec<Value> {
        let (base, bodies) = spawn_chat_mock(refusal).await;
        send(kind, &base, req).await.expect("accepted in the end");
        let bodies = bodies.lock().await;
        bodies
            .iter()
            .map(|body| body["reasoning_effort"].clone())
            .collect()
    }
    let minimized = |model: &str| request(model).with_minimized_reasoning(true);

    for kind in [ProviderKind::Ollama, ProviderKind::LmStudio] {
        assert_eq!(efforts(kind, minimized("qwen3"), |_| None).await, ["none"]);
        // gpt-oss cannot stop reasoning.
        assert_eq!(
            efforts(kind, minimized("gpt-oss:20b"), |_| None).await,
            ["low"]
        );
        assert_eq!(
            efforts(kind, request("qwen3"), |_| None).await,
            [Value::Null]
        );
    }
    // Hosted APIs too: "low" would turn thinking on where it is off by default.
    for kind in [ProviderKind::OpenAiCompatible, ProviderKind::OpenRouter] {
        assert_eq!(
            efforts(kind, minimized("deepseek-v3.2"), |_| None).await,
            ["none"]
        );
        // The answer of OpenRouter for a model that always reasons.
        assert_eq!(
            efforts(kind, minimized("deepseek-r1"), |body| {
                (body["reasoning_effort"] == "none")
                    .then_some("Reasoning is mandatory for this endpoint and cannot be disabled.")
            })
            .await,
            ["none", "low"]
        );
    }
    // Ollama before 0.12.4 accepts no level for most models and does not name the parameter.
    assert_eq!(
        efforts(ProviderKind::Ollama, minimized("qwen3"), |body| {
            match body["reasoning_effort"].as_str()? {
                "none" => Some("think value \"none\" is not supported for this model"),
                _ => Some("think value \"low\" is not supported for this model"),
            }
        })
        .await,
        [json!("none"), json!("low"), Value::Null]
    );
    assert_eq!(
        efforts(ProviderKind::Ollama, minimized("qwen3"), |body| {
            body.get("reasoning_effort")
                .map(|_| "\"qwen3\" does not support thinking")
        })
        .await,
        [json!("none"), json!("low"), Value::Null]
    );
    // An explicit choice of the user is never replaced.
    let mut explicit = minimized("qwen3");
    explicit.params.reasoning_effort = Some(ReasoningEffort::High);
    assert_eq!(
        efforts(ProviderKind::Ollama, explicit, |_| None).await,
        ["high"]
    );
}

/// Ollama and LM Studio on one port. `old-model` has no reported capabilities.
fn capability_app() -> Router {
    Router::new()
        .route(
            "/api/tags",
            get(|| async {
                axum::Json(json!({ "models": [
                    { "name": "gemma3:latest" },
                    { "name": "my-thinker:latest" },
                    { "name": "old-model-r1:latest" },
                ]}))
            }),
        )
        .route(
            "/api/show",
            post(|body: String| async move {
                let body: Value = serde_json::from_str(&body).expect("json");
                axum::Json(match body["model"].as_str() {
                    Some("gemma3:latest") => json!({ "capabilities": ["completion", "vision"] }),
                    Some("my-thinker:latest") => {
                        json!({ "capabilities": ["completion", "tools", "thinking"] })
                    }
                    _ => json!({ "details": {} }),
                })
            }),
        )
        .route(
            "/v1/models",
            get(|| async {
                axum::Json(json!({ "data": [
                    { "id": "some-vlm" },
                    { "id": "tool-llm" },
                    { "id": "not-in-v0" },
                ]}))
            }),
        )
        .route(
            "/api/v0/models",
            get(|| async {
                axum::Json(json!({ "data": [
                    { "id": "some-vlm", "type": "vlm", "capabilities": [] },
                    { "id": "tool-llm", "type": "llm", "capabilities": ["tool_use"] },
                ]}))
            }),
        )
}

/// `(tools, vision, reasoning)` of each model, sorted by id.
fn flags(models: &[shale_core::ModelInfo]) -> Vec<(&str, bool, bool, bool)> {
    let mut flags: Vec<_> = models
        .iter()
        .map(|model| {
            (
                model.id.as_str(),
                model.supports_tools,
                model.supports_vision == Some(true),
                model.supports_reasoning,
            )
        })
        .collect();
    flags.sort_unstable();
    flags
}

const OLLAMA_FLAGS: [(&str, bool, bool, bool); 3] = [
    ("gemma3:latest", false, true, false),
    ("my-thinker:latest", true, false, true),
    // Falls back to the name.
    ("old-model-r1:latest", true, false, true),
];

const LM_STUDIO_FLAGS: [(&str, bool, bool, bool); 3] = [
    ("not-in-v0", true, false, false),
    // No `tool_use` mark: LM Studio still offers tools to it through a generic prompt.
    ("some-vlm", true, true, false),
    ("tool-llm", true, false, false),
];

#[tokio::test]
async fn model_listing_reads_capabilities_from_the_local_server() {
    let base = spawn_mock(capability_app()).await;
    for (kind, base_url, expected) in [
        (ProviderKind::Ollama, base.clone(), OLLAMA_FLAGS),
        (
            ProviderKind::LmStudio,
            format!("{base}/v1"),
            LM_STUDIO_FLAGS,
        ),
    ] {
        let provider = build_provider(&provider_cfg(kind, base_url), None).expect("build");
        let models = provider.list_models().await.expect("list models");
        assert_eq!(flags(&models), expected);
    }
}

#[tokio::test]
async fn runtime_discovery_reads_capabilities_from_the_local_server() {
    let base = spawn_mock(capability_app()).await;
    let target = |id: &str, kind, base_url, probe_kind| LocalRuntimeTarget {
        preset_id: id.into(),
        display_name: id.into(),
        kind,
        base_url,
        probe_kind,
    };
    let targets = [
        target(
            "ollama",
            ProviderKind::Ollama,
            base.clone(),
            LocalProbeKind::OllamaTags,
        ),
        target(
            "lm-studio",
            ProviderKind::LmStudio,
            format!("{base}/v1"),
            LocalProbeKind::OpenAiModels,
        ),
    ];
    let found = discover_local_runtimes_at(&targets, Duration::from_secs(5))
        .await
        .expect("loopback targets");
    assert_eq!(flags(&found[0].models), OLLAMA_FLAGS);
    assert_eq!(flags(&found[1].models), LM_STUDIO_FLAGS);
}

#[tokio::test]
async fn slow_capability_answers_do_not_hold_up_discovery() {
    let app = Router::new()
        .route(
            "/api/tags",
            get(|| async { axum::Json(json!({ "models": [{ "name": "llama3" }] })) }),
        )
        .route(
            "/api/show",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                StatusCode::OK
            }),
        );
    let targets = [LocalRuntimeTarget {
        preset_id: "ollama".into(),
        display_name: "Ollama".into(),
        kind: ProviderKind::Ollama,
        base_url: spawn_mock(app).await,
        probe_kind: LocalProbeKind::OllamaTags,
    }];
    let started = Instant::now();
    let found = discover_local_runtimes_at(&targets, Duration::from_millis(500))
        .await
        .expect("loopback target");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(flags(&found[0].models), [("llama3", true, false, false)]);
}

#[tokio::test]
async fn gemini_minimized_reasoning_lowers_the_thinking_config() {
    let bodies = Bodies::default();
    let recorded = Arc::clone(&bodies);
    let app = Router::new().fallback(move |body: String| {
        let recorded = Arc::clone(&recorded);
        async move {
            recorded
                .lock()
                .await
                .push(serde_json::from_str(&body).expect("json"));
            sse_response(vec![Bytes::from_static(
                b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
            )])
        }
    });
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("test-key")),
    )
    .expect("build gemini");
    for model in ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-3-pro"] {
        let req = request(model).with_minimized_reasoning(true);
        let stream = provider.stream_chat(req, CancellationToken::new()).await;
        assert!(stream.is_ok(), "{model}");
    }
    let bodies = bodies.lock().await;
    let configs: Vec<&Value> = bodies
        .iter()
        .map(|body| &body["generationConfig"]["thinkingConfig"])
        .collect();
    assert_eq!(*configs[0], json!({ "thinkingBudget": 0 }));
    assert_eq!(*configs[1], json!({ "thinkingBudget": 128 }));
    assert_eq!(*configs[2], json!({ "thinkingLevel": "low" }));
}
