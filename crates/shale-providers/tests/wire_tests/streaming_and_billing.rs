use super::*;

#[tokio::test]
async fn cancellation_token_stops_stream_promptly_without_hanging() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = futures::stream::unfold(0u32, |n| async move {
                if n > 0 {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
                let line = format!(
                    "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"tok{n}\"}}}}]}}\n\n"
                );
                Some((Ok::<Bytes, std::io::Error>(Bytes::from(line)), n + 1))
            });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .expect("resp")
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-cancel-test")),
    )
    .expect("build");

    let cancel = CancellationToken::new();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![sample_user_msg("hi")],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, cancel.clone())
        .await
        .expect("stream");

    let first = stream.next().await.expect("first").expect("ok");
    assert_eq!(first, StreamPart::Text("tok0".into()));

    let t0 = Instant::now();
    cancel.cancel();
    let second = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("cancel must not hang")
        .expect("cancelled err");
    assert!(matches!(second, Err(ProviderError::Cancelled)));
    assert!(t0.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn frame_coalescer_batches_320_chunks_per_sec_with_zero_drops() {
    // 4-way concurrent streaming at 80 chunks/sec each (320 chunks/sec aggregate)
    // plus a single 320 chunks/sec stream verifying the 8ms coalescing window.
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = futures::stream::unfold(0usize, |i| async move {
                if i < 120 {
                    tokio::time::sleep(Duration::from_micros(3_125)).await;
                    let payload = format!(
                        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"w{i:03} \"}}}}]}}\n\n"
                    );
                    Some((Ok::<Bytes, std::io::Error>(Bytes::from(payload)), i + 1))
                } else if i == 120 {
                    let tail = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":120,\"total_tokens\":170}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Some((Ok(Bytes::from_static(tail.as_bytes())), i + 1))
                } else {
                    None
                }
            });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .expect("resp")
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-coalesce-test")),
    )
    .expect("build");

    let started = Instant::now();
    let raw = provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("fast")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream");

    let mut coalesced = coalesce_stream(
        raw,
        CoalesceConfig::new(ProviderKind::OpenAi, "gpt-4.1")
            .with_window(DEFAULT_COALESCE_WINDOW)
            .with_started_at(started),
    );

    let mut flush_count = 0usize;
    let mut combined = String::new();
    let mut summary = None;
    while let Some(ev) = coalesced.next().await {
        match ev.expect("ok") {
            CoalescedEvent::Delta(d) => {
                flush_count += 1;
                combined.push_str(&d.text);
            }
            CoalescedEvent::Finished(s) => summary = Some(s),
            _ => {}
        }
    }

    let expected: String = (0..120).map(|i| format!("w{i:03} ")).collect();
    assert_eq!(combined, expected, "zero dropped characters");

    let summary = summary.expect("summary");
    let max_expected_flushes = (summary.latency.total_ms / 8 + 15) as usize;
    assert!(
        flush_count <= max_expected_flushes && flush_count < 120,
        "expected coalesced flushes (< 120 and <= {max_expected_flushes}), got {flush_count} over {}ms",
        summary.latency.total_ms
    );
    assert!(summary.latency.tokens_per_sec > 0.0);
    assert!(summary.cost_usd.is_some());
}

#[tokio::test]
async fn secret_redaction_redirect_policy_and_retry_after() {
    let secret_str = "sk-SUPER-SECRET-VALUE-9876543210";
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let retry_hits_srv = Arc::clone(&retry_hits);

    let app = Router::new()
        .route(
            "/leak/chat/completions",
            post(move || async move {
                // Hostile upstream echoes the secret inside an error JSON body.
                (
                    StatusCode::UNAUTHORIZED,
                    format!(
                        r#"{{"error":{{"message":"Invalid API key provided: {secret_str} at https://x.example/a?key={secret_str}"}}}}"#
                    ),
                )
            }),
        )
        .route(
            "/redir/chat/completions",
            post(|| async {
                Response::builder()
                    .status(StatusCode::TEMPORARY_REDIRECT)
                    .header("location", "https://evil.example/steal")
                    .body(Body::empty())
                    .expect("redir")
            }),
        )
        .route(
            "/retry/chat/completions",
            post(move || {
                let hits = Arc::clone(&retry_hits_srv);
                async move {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        Response::builder()
                            .status(StatusCode::TOO_MANY_REQUESTS)
                            .header("retry-after", "0")
                            .body(Body::from(r#"{"error":{"message":"slow down"}}"#))
                            .expect("429")
                    } else {
                        sse_response(vec![Bytes::from_static(
                            b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                        )])
                    }
                }
            }),
        );

    let base = spawn_mock(app).await;

    // 1. Secret redaction
    let leak_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/leak")),
        Some(SecretKey::new(secret_str)),
    )
    .expect("build");
    let err = match leak_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("hi")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("expected auth error"),
        Err(e) => e,
    };
    let display = err.to_string();
    let debug = format!("{err:?}");
    assert!(matches!(err, ProviderError::Auth { .. }));
    assert!(
        !display.contains(secret_str),
        "leaked in display: {display}"
    );
    assert!(!debug.contains(secret_str), "leaked in debug: {debug}");

    // 2. Redirects are never followed (prevents credential exfiltration across origins)
    let redir_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/redir")),
        Some(SecretKey::new(secret_str)),
    )
    .expect("build");
    let redir_err = match redir_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("hi")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
    {
        Ok(_) => panic!("redirect must fail rather than follow"),
        Err(e) => e,
    };
    assert!(matches!(redir_err, ProviderError::Http { status: 307, .. }));

    // 3. Single Retry-After retry on 429 succeeds
    let retry_provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/retry")),
        Some(SecretKey::new(secret_str)),
    )
    .expect("build");
    let mut stream = retry_provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![sample_user_msg("hi")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("retry succeeds");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "recovered");
    assert_eq!(retry_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn openrouter_pricing_and_local_server_auto_detect() {
    let app = Router::new()
        .route(
            "/or/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(
                    headers.get("x-title").and_then(|v| v.to_str().ok()),
                    Some("Shale")
                );
                axum::Json(json!({
                    "data": [
                        {
                            "id": "openai/gpt-4o",
                            "name": "OpenAI: GPT-4o",
                            "context_length": 128000,
                            "pricing": { "prompt": "0.0000025", "completion": "0.00001" },
                            "architecture": { "input_modalities": ["text", "image"] },
                            "supported_parameters": ["tools", "reasoning"],
                            "top_provider": { "max_completion_tokens": 16384 }
                        },
                        {
                            "id": "openrouter/auto",
                            "name": "Auto",
                            "context_length": 200000,
                            "pricing": { "prompt": "-1", "completion": "-1" }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/api/tags",
            get(|headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_none());
                axum::Json(json!({
                    "models": [
                        { "name": "qwen2.5-coder:14b" },
                        { "name": "deepseek-r1:8b" },
                        { "name": "nomic-embed-text:latest" }
                    ]
                }))
            }),
        )
        .route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                assert!(headers.get("authorization").is_none());
                axum::Json(json!({
                    "data": [
                        { "id": "llama-3.3-70b-instruct" },
                        { "id": "text-embedding-bge" }
                    ]
                }))
            }),
        );

    let base = spawn_mock(app).await;

    // OpenRouter listing works without key and converts per-token USD strings to per-million
    let or_provider = build_provider(
        &provider_cfg(ProviderKind::OpenRouter, format!("{base}/or")),
        None,
    )
    .expect("build openrouter");
    let or_models = or_provider.list_models().await.expect("or models");
    assert_eq!(or_models.len(), 2);
    let gpt4o = &or_models[0];
    assert_eq!(gpt4o.supports_vision, Some(true));
    assert!(gpt4o.supports_tools);
    assert!(gpt4o.supports_reasoning);
    let pricing = gpt4o.pricing.expect("parsed pricing");
    assert!((pricing.input_per_million_usd - 2.5).abs() < 1e-6);
    assert!((pricing.output_per_million_usd - 10.0).abs() < 1e-6);
    assert!(or_models[1].pricing.is_none());

    // Local concurrent auto-detect finds both mock servers and filters embeddings
    let report =
        detect_local_servers_at(&base, &format!("{base}/v1"), Duration::from_millis(500)).await;
    assert!(report.ollama.online);
    assert_eq!(report.ollama.models.len(), 2);
    assert!(report.ollama.models[1].supports_reasoning);
    assert!(report.lm_studio.online);
    assert_eq!(report.lm_studio.models.len(), 1);
    assert_eq!(report.lm_studio.models[0].id, "llama-3.3-70b-instruct");
    assert_eq!(report.online_servers().count(), 2);
}

#[tokio::test]
async fn four_way_arena_parallel_streaming_with_8ms_coalescing() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = futures::stream::unfold(0usize, |i| async move {
                if i < 40 {
                    tokio::time::sleep(Duration::from_millis(12)).await;
                    let payload = format!(
                        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i:02} \"}}}}]}}\n\n"
                    );
                    Some((Ok::<Bytes, std::io::Error>(Bytes::from(payload)), i + 1))
                } else if i == 40 {
                    let tail = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":40,\"total_tokens\":50}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Some((Ok(Bytes::from_static(tail.as_bytes())), i + 1))
                } else {
                    None
                }
            });
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .expect("resp")
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-arena-test")),
    )
    .expect("build");

    let expected: String = (0..40).map(|i| format!("t{i:02} ")).collect();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = Arc::clone(&provider);
        let exp = expected.clone();
        handles.push(tokio::spawn(async move {
            let raw = p
                .stream_chat(
                    ChatRequest::new(
                        "gpt-4.1",
                        vec![sample_user_msg("arena")],
                        ModelParams::default(),
                    ),
                    CancellationToken::new(),
                )
                .await
                .expect("stream");
            let mut coalesced = coalesce_stream(
                raw,
                CoalesceConfig::new(ProviderKind::OpenAi, "gpt-4.1")
                    .with_window(DEFAULT_COALESCE_WINDOW),
            );
            let mut text = String::new();
            let mut done = false;
            while let Some(ev) = coalesced.next().await {
                match ev.expect("ok") {
                    CoalescedEvent::Delta(d) => text.push_str(&d.text),
                    CoalescedEvent::Finished(s) => {
                        assert_eq!(s.usage.unwrap().output_tokens, 40);
                        done = true;
                    }
                    _ => {}
                }
            }
            assert!(done);
            assert_eq!(text, exp);
        }));
    }
    for h in handles {
        h.await.expect("arena column task succeeded");
    }
}

#[tokio::test]
async fn openrouter_usage_maps_cache_write_tokens_and_bills_cache_write_rate() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            sse_response(vec![
                Bytes::from_static(
                    b"data: {\"id\":\"or-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Cached\"},\"finish_reason\":null}]}\n\n",
                ),
                Bytes::from_static(
                    b"data: {\"id\":\"or-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":700000,\"completion_tokens\":50000,\"prompt_tokens_details\":{\"cached_tokens\":200000,\"cache_write_tokens\":400000}}}\n\n",
                ),
                Bytes::from_static(b"data: [DONE]\n\n"),
            ])
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenRouter, format!("{base}/v1")),
        Some(SecretKey::new("sk-or-cache-write-test")),
    )
    .expect("build openrouter");

    let conv_id = ConversationId::new();
    let req = ChatRequest::new(
        "anthropic/claude-opus-4.8",
        vec![Message::user(conv_id, None, "Summarize.")],
        ModelParams::default(),
    );
    let raw = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream_chat");
    let mut coalesced = coalesce_stream(
        raw,
        CoalesceConfig::new(ProviderKind::OpenRouter, "anthropic/claude-opus-4.8"),
    );

    let mut summary = None;
    while let Some(ev) = coalesced.next().await {
        if let CoalescedEvent::Finished(s) = ev.expect("coalesced event") {
            summary = Some(s);
        }
    }

    let summary = summary.expect("finished summary");
    let usage = summary.usage.expect("usage");
    assert_eq!(usage.input_tokens, 700_000);
    assert_eq!(usage.cached_tokens, 200_000);
    assert_eq!(usage.cache_creation_tokens, 400_000);
    assert_eq!(usage.output_tokens, 50_000);

    let cost = summary.cost_usd.expect("cost_usd");
    assert!((cost - 4.35).abs() < 1e-9, "expected $4.35, got {cost}");
}
