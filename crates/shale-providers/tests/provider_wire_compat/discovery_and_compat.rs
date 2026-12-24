use super::*;

#[tokio::test]
async fn openai_compat_list_models_together_groq_mistral_deepseek_discovery() {
    let app = Router::new()
        .route(
            "/together/models",
            get(|| async {
                axum::Json(json!([
                    {
                        "id": "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                        "display_name": "Llama 3.3 70B Instruct Turbo",
                        "type": "chat",
                        "context_length": 131072
                    },
                    {
                        "id": "deepseek-ai/DeepSeek-R1",
                        "display_name": "DeepSeek R1",
                        "type": "chat",
                        "context_length": 163840
                    },
                    {
                        "id": "Qwen/QwQ-32B",
                        "type": "chat",
                        "context_length": 32768
                    },
                    {
                        "id": "BAAI/bge-large-en-v1.5",
                        "type": "embedding",
                        "context_length": 512
                    },
                    {
                        "id": "black-forest-labs/FLUX.1-schnell",
                        "type": "image"
                    }
                ]))
            }),
        )
        .route(
            "/groq/models",
            get(|| async {
                axum::Json(json!({
                    "object": "list",
                    "data": [
                        {
                            "id": "llama-3.3-70b-versatile",
                            "object": "model",
                            "context_window": 131072,
                            "max_completion_tokens": 32768
                        },
                        {
                            "id": "deepseek-r1-distill-llama-70b",
                            "object": "model",
                            "context_window": 131072,
                            "max_completion_tokens": 16384
                        },
                        {
                            "id": "whisper-large-v3",
                            "object": "model"
                        },
                        {
                            "id": "playai-tts",
                            "object": "model"
                        }
                    ]
                }))
            }),
        )
        .route(
            "/mistral/models",
            get(|| async {
                axum::Json(json!({
                    "object": "list",
                    "data": [
                        {
                            "id": "mistral-large-latest",
                            "object": "model",
                            "type": "base",
                            "max_context_length": 131072,
                            "capabilities": {
                                "completion_chat": true,
                                "function_calling": true,
                                "vision": false
                            }
                        },
                        {
                            "id": "pixtral-large-latest",
                            "object": "model",
                            "type": "base",
                            "max_context_length": 131072,
                            "capabilities": {
                                "completion_chat": true,
                                "function_calling": true,
                                "vision": true
                            }
                        },
                        {
                            "id": "mistral-embed",
                            "object": "model",
                            "type": "base",
                            "max_context_length": 8192,
                            "capabilities": {
                                "completion_chat": false
                            }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/deepseek/models",
            get(|| async {
                axum::Json(json!({
                    "object": "list",
                    "data": [
                        { "id": "deepseek-chat", "object": "model" },
                        { "id": "deepseek-reasoner", "object": "model" }
                    ]
                }))
            }),
        );

    let base = spawn_mock(app).await;

    // Together AI (top-level JSON array)
    let together = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/together")),
        None,
    )
    .expect("build together");
    let t_models = together.list_models().await.expect("together models");
    assert_eq!(
        t_models.iter().filter(|m| !m.supports_image_output).count(),
        3
    );
    assert_eq!(
        t_models.iter().filter(|m| m.supports_image_output).count(),
        1,
        "the image model is listed under its own capability"
    );
    let llama = t_models
        .iter()
        .find(|m| m.id == "meta-llama/Llama-3.3-70B-Instruct-Turbo")
        .expect("llama");
    assert_eq!(llama.display_name, "Llama 3.3 70B Instruct Turbo");
    assert_eq!(llama.context_window, 131_072);
    assert!(!llama.supports_reasoning);
    let r1 = t_models
        .iter()
        .find(|m| m.id == "deepseek-ai/DeepSeek-R1")
        .expect("r1");
    assert!(r1.supports_reasoning);
    assert_eq!(r1.context_window, 163_840);
    let qwq = t_models
        .iter()
        .find(|m| m.id == "Qwen/QwQ-32B")
        .expect("qwq");
    assert!(qwq.supports_reasoning);

    // Groq
    let groq = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/groq")),
        None,
    )
    .expect("build groq");
    let g_models = groq.list_models().await.expect("groq models");
    assert_eq!(g_models.len(), 2);
    let g_llama = g_models
        .iter()
        .find(|m| m.id == "llama-3.3-70b-versatile")
        .expect("groq llama");
    assert_eq!(g_llama.context_window, 131_072);
    assert_eq!(g_llama.max_output_tokens, 32_768);
    let g_r1 = g_models
        .iter()
        .find(|m| m.id == "deepseek-r1-distill-llama-70b")
        .expect("groq r1");
    assert!(g_r1.supports_reasoning);

    // Mistral
    let mistral = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/mistral")),
        None,
    )
    .expect("build mistral");
    let m_models = mistral.list_models().await.expect("mistral models");
    assert_eq!(m_models.len(), 2);
    let m_large = m_models
        .iter()
        .find(|m| m.id == "mistral-large-latest")
        .expect("mistral large");
    assert_eq!(m_large.context_window, 131_072);
    assert_eq!(m_large.supports_vision, Some(false));
    let pixtral = m_models
        .iter()
        .find(|m| m.id == "pixtral-large-latest")
        .expect("pixtral");
    assert_eq!(pixtral.supports_vision, Some(true));

    // DeepSeek
    let deepseek = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/deepseek")),
        None,
    )
    .expect("build deepseek");
    let d_models = deepseek.list_models().await.expect("deepseek models");
    assert_eq!(d_models.len(), 2);
    assert!(
        !d_models
            .iter()
            .find(|m| m.id == "deepseek-chat")
            .expect("chat")
            .supports_reasoning
    );
    assert!(
        d_models
            .iter()
            .find(|m| m.id == "deepseek-reasoner")
            .expect("reasoner")
            .supports_reasoning
    );
}

#[tokio::test]
async fn openai_compat_422_retry_deepseek_cache_usage_and_structured_reasoning_preserves_think_tags()
 {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let attempts = Arc::clone(&attempts_srv);
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("json");
                bodies.lock().await.push(parsed.clone());
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert_eq!(parsed["reasoning_effort"], "high");
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        r#"{"detail":[{"loc":["body","reasoning_effort"],"msg":"Extra inputs are not permitted"}]}"#,
                    )
                        .into_response();
                }
                assert!(parsed.get("reasoning_effort").is_none());
                let sse = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Internal analysis.\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Use <think>example</think> in prose.\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_cache_hit_tokens\":800}}\n\n",
                    "data: [DONE]\n\n"
                );
                sse_response(vec![Bytes::from_static(sse.as_bytes())])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAiCompatible, format!("{base}/v1")),
        None,
    )
    .expect("build compat");

    let req = ChatRequest::new(
        "deepseek-reasoner",
        vec![user_msg(ConversationId::new(), "explain think tags")],
        ModelParams {
            reasoning_effort: Some(ReasoningEffort::High),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("422 retry succeeds");

    let mut reasoning = String::new();
    let mut text = String::new();
    let mut usage = None;
    let mut finish = None;
    while let Some(part) = stream.next().await {
        match part.expect("ok") {
            StreamPart::Reasoning(r) => reasoning.push_str(&r),
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Refusal(r) => panic!("unexpected refusal: {r}"),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::TextWasReasoning
            | StreamPart::Progress
            | StreamPart::ToolCall { .. }
            | StreamPart::Image(_)
            | StreamPart::WebResults
            | StreamPart::WebCitation(_)
            | StreamPart::ReplayState { .. } => {}
        }
    }

    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(reasoning, "Internal analysis.");
    assert_eq!(text, "Use <think>example</think> in prose.");
    let usage = usage.expect("usage present");
    assert_eq!(usage.input_tokens, 1000);
    assert_eq!(usage.output_tokens, 50);
    assert_eq!(usage.cached_tokens, 800);
    assert_eq!(finish, Some(FinishReason::Stop));
}

#[tokio::test]
async fn anthropic_and_gemini_list_models_stop_on_repeating_cursors_without_duplicates() {
    let ant_hits = Arc::new(AtomicUsize::new(0));
    let ant_hits_srv = Arc::clone(&ant_hits);
    let gem_hits = Arc::new(AtomicUsize::new(0));
    let gem_hits_srv = Arc::clone(&gem_hits);

    let app = Router::new()
        .route(
            "/anthropic/v1/models",
            get(move || {
                let hits = Arc::clone(&ant_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "data": [
                            { "id": "claude-sonnet-4-5-20250929", "display_name": "Claude Sonnet 4.5" }
                        ],
                        "has_more": true,
                        "last_id": "claude-sonnet-4-5-20250929"
                    }))
                }
            }),
        )
        .route(
            "/gemini/v1beta/models",
            get(move || {
                let hits = Arc::clone(&gem_hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({
                        "models": [
                            {
                                "name": "models/gemini-2.5-pro",
                                "displayName": "Gemini 2.5 Pro",
                                "supportedGenerationMethods": ["generateContent"]
                            }
                        ],
                        "nextPageToken": "tok_stuck"
                    }))
                }
            }),
        );

    let base = spawn_mock(app).await;

    let ant = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/anthropic")),
        Some(SecretKey::new("sk-ant-page")),
    )
    .expect("build anthropic");
    let ant_models = ant.list_models().await.expect("anthropic models");
    assert_eq!(ant_models.len(), 1);
    assert_eq!(ant_models[0].id, "claude-sonnet-4-5-20250929");
    assert_eq!(ant_hits.load(Ordering::SeqCst), 2);

    let gem = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/gemini")),
        Some(SecretKey::new("AIza-gem-page")),
    )
    .expect("build gemini");
    let gem_models = gem.list_models().await.expect("gemini models");
    assert_eq!(gem_models.len(), 1);
    assert_eq!(gem_models[0].id, "gemini-2.5-pro");
    assert_eq!(gem_hits.load(Ordering::SeqCst), 2);
}
