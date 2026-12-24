use super::*;

#[tokio::test]
async fn openai_split_multibyte_utf8_empty_choices_usage_and_parallel_tools() {
    let captured_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_body_srv = Arc::clone(&captured_body);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, body: String| {
            let captured_body = Arc::clone(&captured_body_srv);
            async move {
                assert_eq!(
                    headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer sk-test-openai-key")
                );
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                *captured_body.lock().await = Some(parsed);

                // Deliberately split a 4-byte UTF-8 emoji (`🦀` = F0 9F A6 80) across chunks,
                // interleave two parallel tool calls by index, include an OpenRouter-style
                // comment keep-alive, and end with an empty-choices final usage chunk + [DONE].
                let raw_sse = concat!(
                    ": OPENROUTER PROCESSING\n\n",
                    "data: {\"id\":\"cmpl_1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello 🦀🔥 world!\"}}],\"usage\":null}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"fs__read_file\",\"arguments\":\"\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"fs__list_dir\",\"arguments\":\"{\\\"dir\\\":\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"\\\".\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":null}\n\n",
                    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"total_tokens\":165,\"prompt_tokens_details\":{\"cached_tokens\":20},\"completion_tokens_details\":{\"reasoning_tokens\":5}}}\n\n",
                    "data: [DONE]\n\n"
                );
                // Slice into tiny 7-byte chunks so multi-byte UTF-8 emojis and JSON lines split mid-character.
                let chunks: Vec<Bytes> = raw_sse
                    .as_bytes()
                    .chunks(7)
                    .map(Bytes::copy_from_slice)
                    .collect();
                sse_response(chunks)
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test-openai-key")),
    )
    .expect("build openai");

    let tools = vec![
        McpToolSpec {
            server_id: "fs".into(),
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
        McpToolSpec {
            server_id: "fs".into(),
            name: "list_dir".into(),
            description: "List directory".into(),
            input_schema: json!({"type": "object", "properties": {"dir": {"type": "string"}}}),
            ..McpToolSpec::default()
        },
    ];
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![sample_user_msg("inspect repo")],
        ModelParams {
            system_prompt: Some("You are Shale.".into()),
            ..ModelParams::default()
        },
    )
    .with_tools(tools);

    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream_chat");

    let mut text = String::new();
    let mut calls = Vec::new();
    let mut usage = None;
    let mut finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("stream part") {
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Refusal(r) => panic!("unexpected refusal: {r}"),
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                ..
            } => calls.push((provider_call_id, name, arguments)),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::WebResults => panic!("unexpected web results"),
            StreamPart::WebCitation(page) => panic!("unexpected citation: {page:?}"),
            StreamPart::ReplayState { state, .. } => panic!("unexpected replay state: {state}"),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::Image(_) => panic!("unexpected image"),
            StreamPart::TextWasReasoning | StreamPart::Progress | StreamPart::Reasoning(_) => {}
        }
    }

    assert_eq!(text, "Hello 🦀🔥 world!");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "call_a");
    assert_eq!(calls[0].1, "fs__read_file");
    assert_eq!(calls[0].2, json!({"path": "Cargo.toml"}));
    assert_eq!(calls[1].0, "call_b");
    assert_eq!(calls[1].1, "fs__list_dir");
    assert_eq!(calls[1].2, json!({"dir": "."}));

    let usage = usage.expect("usage present");
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 45);
    assert_eq!(usage.cached_tokens, 20);
    assert_eq!(usage.reasoning_tokens, 5);
    assert_eq!(finish, Some(FinishReason::ToolCalls));

    let sent = captured_body.lock().await.clone().expect("captured body");
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][0]["content"], "You are Shale.");
}

#[tokio::test]
async fn openai_reasoning_model_request_shape_and_stream_options_fallback() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let last_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let last_body_srv = Arc::clone(&last_body);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let attempts = Arc::clone(&attempts_srv);
            let last_body = Arc::clone(&last_body_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("json");
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                *last_body.lock().await = Some(parsed);
                if n == 0 {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"message":"Unknown parameter: stream_options"}}"#,
                    )
                        .into_response();
                }
                sse_response(vec![Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-reasoning-test")),
    )
    .expect("build");

    let req = ChatRequest::new(
        "o4-mini",
        vec![sample_user_msg("solve")],
        ModelParams {
            temperature: Some(0.9),
            top_p: Some(0.8),
            max_tokens: Some(4096),
            reasoning_effort: Some(ReasoningEffort::High),
            system_prompt: None,
            tools_enabled: true,
            local_only: false,
        },
    );

    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("fallback retry succeeds");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);

    let sent = last_body.lock().await.clone().expect("body");
    assert_eq!(sent["max_completion_tokens"], 4096);
    assert!(sent.get("max_tokens").is_none());
    // This is not OpenAI's own address, and the server did not reject them.
    assert!(sent.get("temperature").is_some());
    assert!(sent.get("top_p").is_some());
    assert!(sent.get("stream_options").is_none());
    assert_eq!(sent["reasoning_effort"], "high");
}

#[tokio::test]
async fn inline_think_tags_split_across_chunks() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let events = [
                r#"{"choices":[{"index":0,"delta":{"content":"<th"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"ink>\nstep 1"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":" -> step 2</th"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"ink>\n\nFinal answer"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            ];
            let chunks: Vec<Bytes> = events
                .iter()
                .map(|e| Bytes::from(format!("data: {e}\n\n")))
                .collect();
            // Intentionally omit `[DONE]` to also test local-server EOF tolerance after finish_reason.
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    // Notice Ollama base URL WITHOUT `/v1` — provider must normalize to `/v1/chat/completions`!
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");

    let req = ChatRequest::new(
        "deepseek-r1:8b",
        vec![sample_user_msg("think")],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");

    let mut reasoning = String::new();
    let mut text = String::new();
    let mut finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("ok") {
            StreamPart::Reasoning(r) => reasoning.push_str(&r),
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Finish(f) => finish = Some(f),
            _ => {}
        }
    }
    assert_eq!(reasoning, "step 1 -> step 2");
    assert_eq!(text, "Final answer");
    assert_eq!(finish, Some(FinishReason::Stop));
}

#[tokio::test]
async fn openai_non_reasoning_models_omit_reasoning_effort_and_400_fallback_strips_it() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let bodies_srv = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                bodies_srv.lock().await.push(parsed.clone());

                let model = parsed["model"].as_str().unwrap_or("");
                // Reject `stream_options` first on custom-compat, then reject `reasoning_effort`.
                if model == "compat-model" && parsed.get("stream_options").is_some() {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"message":"Unknown parameter: stream_options"}}"#,
                    )
                        .into_response();
                }
                if (model == "compat-model" || model == "o3-legacy")
                    && parsed.get("reasoning_effort").is_some()
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort"}}"#,
                    )
                        .into_response();
                }

                sse_response(vec![Bytes::from(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                )])
            }
        }),
    );

    let base = spawn_mock(app).await;

    // 1. Non-reasoning OpenAI models must NEVER receive `reasoning_effort`.
    let openai = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-openai-test")),
    )
    .expect("build openai");

    for non_reasoning_model in ["gpt-4.1", "gpt-4o", "gpt-5-chat-latest"] {
        let mut s = openai
            .stream_chat(
                ChatRequest::new(
                    non_reasoning_model,
                    vec![sample_user_msg("hi")],
                    ModelParams {
                        temperature: Some(0.5),
                        reasoning_effort: Some(ReasoningEffort::Medium),
                        ..ModelParams::default()
                    },
                ),
                CancellationToken::new(),
            )
            .await
            .expect("non-reasoning OpenAI stream succeeds");
        while let Some(ev) = s.next().await {
            ev.expect("clean part");
        }
    }

    // 2. OpenAI-compatible gateway: strips `stream_options` then `reasoning_effort` on HTTP 400.
    let compat = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/v1")),
        Some(SecretKey::new("sk-compat-test")),
    )
    .expect("build compat");

    let mut s = compat
        .stream_chat(
            ChatRequest::new(
                "compat-model",
                vec![sample_user_msg("hi")],
                ModelParams {
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("compat retries past stream_options and reasoning_effort 400s");
    let mut text = String::new();
    while let Some(ev) = s.next().await {
        if let StreamPart::Text(t) = ev.expect("clean part") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "ok");

    // 3. OpenAI reasoning model (`o3-legacy`) sends `reasoning_effort` initially, then retries without it on 400.
    let mut s = openai
        .stream_chat(
            ChatRequest::new(
                "o3-legacy",
                vec![sample_user_msg("hi")],
                ModelParams {
                    reasoning_effort: Some(ReasoningEffort::High),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("o3-legacy falls back without reasoning_effort");
    while let Some(ev) = s.next().await {
        ev.expect("clean part");
    }

    let recorded = bodies.lock().await;
    // 3 non-reasoning OpenAI calls + 3 compat calls (400 stream_options -> 400 reasoning_effort -> 200)
    // + 2 o3-legacy calls (400 reasoning_effort -> 200) = 8 requests total.
    assert_eq!(recorded.len(), 8);

    for idx in 0..3 {
        assert!(
            recorded[idx].get("reasoning_effort").is_none(),
            "non-reasoning model {} must omit reasoning_effort",
            recorded[idx]["model"]
        );
        assert_eq!(recorded[idx]["temperature"], 0.5);
    }

    // Compat sequence
    assert!(recorded[3].get("stream_options").is_some());
    assert_eq!(recorded[3]["reasoning_effort"], "high");
    assert!(recorded[4].get("stream_options").is_none());
    assert_eq!(recorded[4]["reasoning_effort"], "high");
    assert!(recorded[5].get("stream_options").is_none());
    assert!(recorded[5].get("reasoning_effort").is_none());

    // OpenAI reasoning fallback sequence
    assert_eq!(recorded[6]["reasoning_effort"], "high");
    assert!(recorded[7].get("reasoning_effort").is_none());
}

#[tokio::test]
async fn openai_list_models_excludes_responses_only_models() {
    let app = Router::new().route(
        "/v1/models",
        get(|| async {
            axum::Json(json!({
                "object": "list",
                "data": [
                    { "id": "gpt-4o", "object": "model" },
                    { "id": "gpt-4.1", "object": "model" },
                    { "id": "gpt-5", "object": "model" },
                    { "id": "gpt-5-mini", "object": "model" },
                    { "id": "gpt-5-chat-latest", "object": "model" },
                    { "id": "o3", "object": "model" },
                    { "id": "o4-mini", "object": "model" },
                    { "id": "o1-pro", "object": "model" },
                    { "id": "o1-pro-2025-03-19", "object": "model" },
                    { "id": "o3-pro", "object": "model" },
                    { "id": "o3-pro-2025-06-10", "object": "model" },
                    { "id": "gpt-5-pro", "object": "model" },
                    { "id": "gpt-5-pro-2025-10-06", "object": "model" },
                    { "id": "gpt-5.2-pro", "object": "model" },
                    { "id": "gpt-5-codex", "object": "model" },
                    { "id": "gpt-5.1-codex-mini", "object": "model" },
                    { "id": "codex-mini-latest", "object": "model" },
                    { "id": "o3-deep-research", "object": "model" },
                    { "id": "o4-mini-deep-research-2025-06-26", "object": "model" },
                    { "id": "computer-use-preview", "object": "model" },
                    { "id": "gpt-image-1", "object": "model" },
                    { "id": "gpt-4o-realtime-preview", "object": "model" },
                    { "id": "text-embedding-3-large", "object": "model" },
                    { "id": "whisper-1", "object": "model" }
                ]
            }))
        }),
    );

    let base = spawn_mock(app).await;
    let openai = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-openai-test")),
    )
    .expect("build openai");

    let models = openai.list_models().await.expect("list_models");
    let (image, chat): (Vec<_>, Vec<_>) = models.iter().partition(|m| m.supports_image_output);
    let image_ids: Vec<&str> = image.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(image_ids, vec!["gpt-image-1"]);
    let ids: Vec<&str> = chat.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "gpt-4.1",
            "gpt-4o",
            "gpt-5",
            "gpt-5-chat-latest",
            "gpt-5-mini",
            "o3",
            "o4-mini",
        ]
    );
}

/// Streams one answer that ends with `usage` and returns what the decoder reports.
async fn decoded_usage(
    kind: ProviderKind,
    model: &str,
    usage: Value,
) -> shale_core::provider::TokenUsage {
    let sse = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": usage}),
    );
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let sse = sse.clone();
            async move { sse_response(vec![Bytes::from(sse)]) }
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(kind, format!("{base}/v1")),
        Some(SecretKey::new("sk-usage-test")),
    )
    .expect("build");
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(model, vec![sample_user_msg("hi")], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .expect("stream_chat");
    let mut reported = None;
    while let Some(part) = stream.next().await {
        if let StreamPart::Usage(usage) = part.expect("stream part") {
            reported = Some(usage);
        }
    }
    reported.expect("usage reported")
}

#[tokio::test]
async fn reasoning_tokens_are_billed_once_whether_or_not_completion_tokens_include_them() {
    // The sample answer of xAI's Chat Completions reference: 32 + 9 + 94 = 135.
    let xai = decoded_usage(
        ProviderKind::OpenAiCompatible,
        "grok-4.7",
        json!({
            "prompt_tokens": 32,
            "completion_tokens": 9,
            "total_tokens": 135,
            "prompt_tokens_details": {"cached_tokens": 6},
            "completion_tokens_details": {"reasoning_tokens": 94}
        }),
    )
    .await;
    assert_eq!(xai.input_tokens, 32);
    assert_eq!(xai.output_tokens, 103);
    assert_eq!(xai.reasoning_tokens, 94);
    let cost = shale_core::provider::estimate_cost_for_model(
        ProviderKind::OpenAiCompatible,
        "grok-4.7",
        &xai,
    )
    .expect("grok-4.7 is priced");
    assert!((cost - 0.000_673).abs() < 1e-12, "got {cost}");

    // Every other server includes reasoning in `completion_tokens`, also for Grok through
    // OpenRouter. Without a total there is no evidence of separate counting.
    for (kind, model, total) in [
        (ProviderKind::OpenAi, "gpt-6.2-sol", Some(135)),
        (ProviderKind::OpenRouter, "x-ai/grok-4.7", Some(135)),
        (
            ProviderKind::OpenAiCompatible,
            "deepseek-reasoner",
            Some(135),
        ),
        (ProviderKind::OpenAiCompatible, "deepseek-reasoner", None),
    ] {
        let mut usage = json!({
            "prompt_tokens": 32,
            "completion_tokens": 103,
            "completion_tokens_details": {"reasoning_tokens": 94}
        });
        if let Some(total) = total {
            usage["total_tokens"] = json!(total);
        }
        let decoded = decoded_usage(kind, model, usage).await;
        assert_eq!(decoded.output_tokens, 103, "{model}, total {total:?}");
        assert_eq!(decoded.reasoning_tokens, 94, "{model}, total {total:?}");
    }
}

/// xAI reports reasoning beside `completion_tokens`. The numbers are from its API reference.
#[tokio::test]
async fn reasoning_reported_beside_the_completion_counts_as_output() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let raw_sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":32,\"completion_tokens\":9,\"total_tokens\":151,\"prompt_tokens_details\":{\"cached_tokens\":8},\"completion_tokens_details\":{\"reasoning_tokens\":110}}}\n\n",
                "data: [DONE]\n\n",
            );
            ([("content-type", "text/event-stream")], raw_sse)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test-openai-key")),
    )
    .expect("build openai");

    let req = ChatRequest::new(
        "grok-4",
        vec![sample_user_msg("Hi")],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream_chat");
    let mut usage = None;
    while let Some(item) = stream.next().await {
        if let StreamPart::Usage(u) = item.expect("stream part") {
            usage = Some(u);
        }
    }
    let usage = usage.expect("usage present");
    assert_eq!((usage.input_tokens, usage.cached_tokens), (32, 8));
    assert_eq!((usage.output_tokens, usage.reasoning_tokens), (119, 110));
    assert_eq!(usage.visible_output_tokens(), 9);
    assert_eq!(usage.total_tokens(), 151);
}

const MAX_TOKENS_REJECTED: &str = "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.";

/// A chat server that answers 400 with the message `reject` returns for a
/// request body, or streams "ok". Records every body.
async fn spawn_picky_server(
    reject: fn(&Value) -> Option<&'static str>,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let recorded = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let recorded = Arc::clone(&recorded);
            async move {
                let body: Value = serde_json::from_str(&body).expect("json body");
                let rejection = reject(&body);
                recorded.lock().await.push(body);
                match rejection {
                    Some(message) => (
                        StatusCode::BAD_REQUEST,
                        axum::Json(json!({ "error": { "message": message } })),
                    )
                        .into_response(),
                    None => sse_response(vec![Bytes::from_static(
                        b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )]),
                }
            }
        }),
    );
    (format!("{}/v1", spawn_mock(app).await), bodies)
}

/// Sends one message with the params that a new chat has, and returns the
/// request bodies that it took.
async fn send_with_default_params(
    provider: &dyn shale_providers::LlmProvider,
    bodies: &Mutex<Vec<Value>>,
    model: &str,
    reasoning_effort: Option<ReasoningEffort>,
) -> (Result<(), ProviderError>, Vec<Value>) {
    let params = ModelParams {
        temperature: Some(0.5),
        top_p: Some(0.75),
        max_tokens: Some(8192),
        reasoning_effort,
        system_prompt: None,
        tools_enabled: true,
        local_only: false,
    };
    let request = ChatRequest::new(model, vec![sample_user_msg("hi")], params);
    let result = match provider
        .stream_chat(request, CancellationToken::new())
        .await
    {
        Ok(mut stream) => {
            while let Some(part) = stream.next().await {
                part.expect("clean part");
            }
            Ok(())
        }
        Err(err) => Err(err),
    };
    (result, std::mem::take(&mut *bodies.lock().await))
}

/// The optional parameters in `body`, in a fixed order.
fn sent_params(body: &Value) -> Vec<&'static str> {
    [
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
        "reasoning_effort",
    ]
    .into_iter()
    .filter(|name| body.get(name).is_some())
    .collect()
}

#[tokio::test]
async fn openai_reasoning_models_behind_gateways_get_max_completion_tokens_at_once() {
    let (base, bodies) = spawn_picky_server(|_| None).await;
    // Only the name of the limit follows from the model name. What the user set
    // is sent, and the server decides.
    let reasoning = [
        "max_completion_tokens",
        "temperature",
        "top_p",
        "reasoning_effort",
    ]
    .as_slice();
    let ordinary = ["max_tokens", "temperature", "top_p", "reasoning_effort"].as_slice();
    for (kind, model, expected) in [
        (ProviderKind::OpenAiCompatible, "o4-mini", reasoning),
        (ProviderKind::OpenAiCompatible, "azure/gpt-5", reasoning),
        (ProviderKind::OpenRouter, "openai/o3", reasoning),
        (ProviderKind::OpenAiCompatible, "gpt-4o", ordinary),
        (ProviderKind::OpenAiCompatible, "mistral-large", ordinary),
        // A local model with such a name is not one of OpenAI's hosted models.
        (ProviderKind::LmStudio, "o1-tune", ordinary),
    ] {
        let provider = build_provider(
            &provider_cfg(kind, base.clone()),
            Some(SecretKey::new("sk-gateway-test")),
        )
        .expect("build");
        let effort = Some(ReasoningEffort::Low);
        let (result, sent) = send_with_default_params(&*provider, &bodies, model, effort).await;
        result.expect("accepted");
        assert_eq!(sent.len(), 1, "{model}");
        assert_eq!(sent_params(&sent[0]), expected, "{model}");
    }
}

#[tokio::test]
async fn unknown_deployment_learns_max_completion_tokens_from_the_400_and_remembers_it() {
    let (base, bodies) = spawn_picky_server(|body| {
        if body["model"] == "plain" {
            None
        } else if body.get("max_tokens").is_some() {
            Some(MAX_TOKENS_REJECTED)
        } else if body.get("temperature").is_some() && body.get("reasoning_effort").is_some() {
            Some("Unsupported value: 'temperature' does not support 0.5 with this model. Only the default (1) value is supported.")
        } else {
            None
        }
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");

    let (result, sent) = send_with_default_params(&*provider, &bodies, "my-deployment", None).await;
    result.expect("one retry fixes the request");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["max_tokens"], 8192);
    assert_eq!(sent[1]["max_completion_tokens"], 8192);
    // Only the rejected parameter changes.
    let accepted = ["max_completion_tokens", "temperature", "top_p"];
    assert_eq!(sent_params(&sent[1]), accepted);

    let (result, sent) = send_with_default_params(&*provider, &bodies, "my-deployment", None).await;
    result.expect("accepted");
    assert_eq!(sent.len(), 1, "the accepted name is remembered");
    assert_eq!(sent_params(&sent[0]), accepted);

    // With reasoning on, this model also rejects `temperature`.
    let effort = Some(ReasoningEffort::High);
    let accepted = ["max_completion_tokens", "top_p", "reasoning_effort"];
    for attempts in [3, 1] {
        let (result, sent) =
            send_with_default_params(&*provider, &bodies, "my-deployment", effort).await;
        result.expect("accepted");
        assert_eq!(sent.len(), attempts);
        assert_eq!(sent_params(&sent[attempts - 1]), accepted);
    }

    // What one model needs says nothing about another one, nor about the same
    // one without reasoning.
    let (_, sent) = send_with_default_params(&*provider, &bodies, "plain", None).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent_params(&sent[0]),
        ["max_tokens", "temperature", "top_p"]
    );
    let (_, sent) = send_with_default_params(&*provider, &bodies, "my-deployment", None).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].get("temperature").is_some());
}

#[tokio::test]
async fn sampling_parameter_that_an_error_lists_as_supported_is_not_dropped_for_good() {
    let (base, bodies) = spawn_picky_server(|body| {
        body.get("stream_options")
            .map(|_| "Unknown parameter: stream_options. Supported: model, max_tokens, temperature")
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    for _ in 0..2 {
        let (result, sent) = send_with_default_params(&*provider, &bodies, "m", None).await;
        result.expect("accepted");
        assert_eq!(sent.len(), 2);
        assert_eq!(
            sent_params(&sent[0]),
            ["max_tokens", "temperature", "top_p"]
        );
        assert_eq!(sent[1]["max_tokens"], 8192);
    }
}

#[tokio::test]
async fn server_that_knows_only_max_tokens_gets_it_for_a_reasoning_model_name() {
    let (base, bodies) = spawn_picky_server(|body| {
        body.get("max_completion_tokens")
            .map(|_| "[{'type': 'extra_forbidden', 'loc': ('body', 'max_completion_tokens'), 'msg': 'Extra inputs are not permitted', 'input': 8192}]")
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    for attempts in [2, 1] {
        let (result, sent) = send_with_default_params(&*provider, &bodies, "gpt-5", None).await;
        result.expect("accepted");
        assert_eq!(sent.len(), attempts);
        let accepted = ["max_tokens", "temperature", "top_p"];
        assert_eq!(sent_params(&sent[attempts - 1]), accepted);
    }
}

#[tokio::test]
async fn gateway_keeps_temperature_for_a_model_that_accepts_it_and_reports_a_refusal_once() {
    let (base, bodies) = spawn_picky_server(|body| {
        if body.get("reasoning_effort").is_none() {
            None
        } else if body.get("temperature").is_some() {
            Some("Unsupported parameter: 'temperature' is not supported with this model.")
        } else if body.get("top_p").is_some() {
            Some("Unsupported parameter: 'top_p' is not supported with this model.")
        } else {
            None
        }
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    let params = |reasoning_effort| ModelParams {
        temperature: Some(0.5),
        top_p: Some(0.75),
        reasoning_effort,
        ..ModelParams::default()
    };

    let (result, sent) = send_with_default_params(&*provider, &bodies, "gpt-5.4", None).await;
    result.expect("accepted");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["temperature"], 0.5);
    assert_eq!(sent[0]["top_p"], 0.75);
    let ignored = provider.take_ignored_params("gpt-5.4", &params(None));
    assert!(ignored.is_empty(), "{ignored:?}");

    let effort = Some(ReasoningEffort::High);
    for (attempts, reported) in [(3, ["Temperature", "Top-p"].as_slice()), (1, &[])] {
        let (result, sent) = send_with_default_params(&*provider, &bodies, "gpt-5.4", effort).await;
        result.expect("accepted");
        assert_eq!(sent.len(), attempts);
        let ignored = provider.take_ignored_params("gpt-5.4", &params(effort));
        assert_eq!(ignored, reported);
    }
}

#[tokio::test]
async fn rejected_limit_is_renamed_before_parameters_that_the_error_lists_as_supported() {
    let (base, bodies) = spawn_picky_server(|body| {
        body.get("max_tokens").map(|_| {
            "Unsupported parameter: 'max_tokens'. Supported parameters: max_completion_tokens, temperature, top_p"
        })
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    for attempts in [2, 1] {
        let (result, sent) = send_with_default_params(&*provider, &bodies, "m", None).await;
        result.expect("accepted");
        assert_eq!(sent.len(), attempts);
        let accepted = ["max_completion_tokens", "temperature", "top_p"];
        assert_eq!(sent_params(&sent[attempts - 1]), accepted);
    }
}

#[tokio::test]
async fn first_error_is_shown_when_the_renamed_limit_is_rejected_too() {
    const FIRST: &str = "max_tokens is not supported for this deployment";
    let (base, bodies) = spawn_picky_server(|body| {
        if body.get("max_tokens").is_some() {
            Some(FIRST)
        } else {
            Some("Unrecognized request argument supplied: max_completion_tokens. Supported: max_tokens, temperature")
        }
    })
    .await;
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    // The failed rename must not be remembered either.
    for _ in 0..2 {
        let (result, sent) = send_with_default_params(&*provider, &bodies, "m", None).await;
        let err = result.expect_err("both names are rejected").to_string();
        assert!(err.contains(FIRST), "{err}");
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["max_tokens"], 8192);
    }
}

#[tokio::test]
async fn token_limit_is_not_renamed_unless_the_server_rejects_its_name() {
    for message in [
        // Sent after the model has already generated tokens.
        "Could not finish the message because max_tokens or model output limit was reached. Please try again with higher max_tokens.",
        // vLLM
        "'max_tokens' or 'max_completion_tokens' is too large: 8192. This model's maximum context length is 4096 tokens.",
        "max_tokens is too large: 8192. This model supports at most 4096 completion tokens.",
        "max_tokens 8192 is not supported by this model, the maximum is 4096",
        "Unsupported value: max_tokens must be between 1 and 4096",
        "Unknown parameter: 'messages[0].name'.",
    ] {
        assert_eq!(attempts_until_error(message).await, 1, "{message}");
    }
    // A server that keeps rejecting the request must not cause a loop.
    assert_eq!(attempts_until_error(MAX_TOKENS_REJECTED).await, 2);
}

/// Requests sent to a server that answers every one with `message`.
async fn attempts_until_error(message: &'static str) -> usize {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempts);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(json!({ "error": { "message": message } })),
                )
            }
        }),
    );
    let base = format!("{}/v1", spawn_mock(app).await);
    let provider = build_provider(&provider_cfg(ProviderKind::OpenAiCompatible, base), None)
        .expect("build compat");
    let (result, _) =
        send_with_default_params(&*provider, &Mutex::default(), "my-deployment", None).await;
    let err = result.expect_err("every attempt is rejected");
    assert!(err.to_string().contains(message), "{err}");
    attempts.load(Ordering::SeqCst)
}

#[tokio::test]
async fn openai_refusal_only_stream_split_chunks_usage_frame_and_normal_content_control() {
    let app = Router::new()
        .route(
            "/refusal-split/v1/chat/completions",
            post(|| async {
                let events = [
                    r#"{"id":"cmpl_ref_1","choices":[{"index":0,"delta":{"role":"assistant","content":null,"refusal":""},"finish_reason":null}],"usage":null}"#,
                    r#"{"id":"cmpl_ref_1","choices":[{"index":0,"delta":{"refusal":"I can’t "},"finish_reason":null}],"usage":null}"#,
                    r#"{"id":"cmpl_ref_1","choices":[{"index":0,"delta":{"refusal":"help with "},"finish_reason":null}],"usage":null}"#,
                    r#"{"id":"cmpl_ref_1","choices":[{"index":0,"delta":{"refusal":"that."},"finish_reason":"stop"}],"usage":null}"#,
                    r#"{"id":"cmpl_ref_1","choices":[],"usage":{"prompt_tokens":23,"completion_tokens":7,"total_tokens":30}}"#,
                    "[DONE]",
                ];
                let chunks: Vec<Bytes> = events
                    .iter()
                    .map(|e| Bytes::from(format!("data: {e}\n\n")))
                    .collect();
                sse_response(chunks)
            }),
        )
        .route(
            "/content-control/v1/chat/completions",
            post(|| async {
                let events = [
                    r#"{"id":"cmpl_ok_1","choices":[{"index":0,"delta":{"role":"assistant","content":"Normal ","refusal":null},"finish_reason":null}],"usage":null}"#,
                    r#"{"id":"cmpl_ok_1","choices":[{"index":0,"delta":{"content":"reply.","refusal":null},"finish_reason":"stop"}],"usage":null}"#,
                    r#"{"id":"cmpl_ok_1","choices":[],"usage":{"prompt_tokens":15,"completion_tokens":4,"total_tokens":19}}"#,
                    "[DONE]",
                ];
                let chunks: Vec<Bytes> = events
                    .iter()
                    .map(|e| Bytes::from(format!("data: {e}\n\n")))
                    .collect();
                sse_response(chunks)
            }),
        )
        .route(
            "/mixed/v1/chat/completions",
            post(|| async {
                let events = [
                    r#"{"id":"cmpl_mix_1","choices":[{"index":0,"delta":{"content":"First part. "},"finish_reason":null}]}"#,
                    r#"{"id":"cmpl_mix_1","choices":[{"index":0,"delta":{"content":"Second part. ","refusal":"Refusal tail."},"finish_reason":"stop"}]}"#,
                    r#"{"id":"cmpl_mix_1","choices":[],"usage":{"prompt_tokens":19,"completion_tokens":8,"total_tokens":27}}"#,
                    "[DONE]",
                ];
                let chunks: Vec<Bytes> = events
                    .iter()
                    .map(|e| Bytes::from(format!("data: {e}\n\n")))
                    .collect();
                sse_response(chunks)
            }),
        );

    let base = spawn_mock(app).await;

    // 1. Refusal-only stream split across chunks + final usage-only frame + [DONE].
    let refusal_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/refusal-split/v1")),
        Some(SecretKey::new("sk-test-refusal")),
    )
    .expect("build openai provider");
    let mut stream = refusal_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("refusal prompt")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("refusal stream");

    let mut refusal_parts = Vec::new();
    let mut usage = None;
    let mut finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("clean refusal part") {
            StreamPart::Refusal(t) => refusal_parts.push(t),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            other => panic!("unexpected stream part in refusal stream: {other:?}"),
        }
    }
    assert_eq!(refusal_parts, vec!["I can’t ", "help with ", "that."]);
    assert_eq!(refusal_parts.concat(), "I can’t help with that.");
    let usage = usage.expect("usage-only frame preserved");
    assert_eq!(usage.input_tokens, 23);
    assert_eq!(usage.output_tokens, 7);
    assert_eq!(finish, Some(FinishReason::Stop));

    // 2. Normal content stream control case (with `"refusal": null`).
    let content_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/content-control/v1")),
        Some(SecretKey::new("sk-test-content")),
    )
    .expect("build openai provider");
    let mut stream = content_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("normal prompt")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("content stream");

    let mut content_parts = Vec::new();
    let mut content_usage = None;
    let mut content_finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("clean content part") {
            StreamPart::Text(t) => content_parts.push(t),
            StreamPart::Usage(u) => content_usage = Some(u),
            StreamPart::Finish(f) => content_finish = Some(f),
            other => panic!("unexpected stream part in normal stream: {other:?}"),
        }
    }
    assert_eq!(content_parts, vec!["Normal ", "reply."]);
    assert_eq!(content_parts.concat(), "Normal reply.");
    let content_usage = content_usage.expect("normal stream usage");
    assert_eq!(content_usage.input_tokens, 15);
    assert_eq!(content_usage.output_tokens, 4);
    assert_eq!(content_finish, Some(FinishReason::Stop));

    // 3. Mixed `content` and `refusal` stream preserves both in order.
    let mixed_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/mixed/v1")),
        Some(SecretKey::new("sk-test-mixed")),
    )
    .expect("build openai provider");
    let mut stream = mixed_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("mixed prompt")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("mixed stream");

    let mut mixed_parts = Vec::new();
    let mut mixed_usage = None;
    let mut mixed_finish = None;
    while let Some(item) = stream.next().await {
        match item.expect("clean mixed part") {
            part @ (StreamPart::Text(_) | StreamPart::Refusal(_)) => mixed_parts.push(part),
            StreamPart::Usage(u) => mixed_usage = Some(u),
            StreamPart::Finish(f) => mixed_finish = Some(f),
            other => panic!("unexpected stream part in mixed stream: {other:?}"),
        }
    }
    assert_eq!(
        mixed_parts,
        vec![
            StreamPart::Text("First part. ".into()),
            StreamPart::Text("Second part. ".into()),
            StreamPart::Refusal("Refusal tail.".into()),
        ]
    );
    let mixed_usage = mixed_usage.expect("mixed stream usage");
    assert_eq!(mixed_usage.input_tokens, 19);
    assert_eq!(mixed_usage.output_tokens, 8);
    assert_eq!(mixed_finish, Some(FinishReason::Stop));
}
