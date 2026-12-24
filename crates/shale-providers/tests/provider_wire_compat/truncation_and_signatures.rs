use super::*;

// ============================================================================
// Issue #39: Tool-call truncation, unique synthetic IDs, interleaved thinking,
// content_block.input, and split OpenAI function.name deltas
// ============================================================================

#[tokio::test]
async fn openai_eof_during_partial_or_empty_tool_call_returns_truncated() {
    let app = Router::new()
        .route(
            "/partial/chat/completions",
            post(|| async {
                sse_response(vec![Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"fs__read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                )])
            }),
        )
        .route(
            "/empty-args/chat/completions",
            post(|| async {
                sse_response(vec![Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_2\",\"type\":\"function\",\"function\":{\"name\":\"fs__read_file\",\"arguments\":\"\"}}]}}]}\n\n",
                )])
            }),
        );

    let base = spawn_mock(app).await;
    for path in ["partial", "empty-args"] {
        let provider = build_provider(
            &provider_cfg(ProviderKind::OpenAi, format!("{base}/{path}")),
            Some(SecretKey::new("sk-test-trunc")),
        )
        .expect("build provider");

        let req = ChatRequest::new(
            "gpt-4.1",
            vec![user_msg(ConversationId::new(), "read file")],
            ModelParams::default(),
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream");

        let mut saw_tool_call = false;
        let mut saw_finish = false;
        let mut saw_truncated = false;
        while let Some(item) = stream.next().await {
            match item {
                Ok(StreamPart::ToolCall { .. }) => saw_tool_call = true,
                Ok(StreamPart::Finish(_)) => saw_finish = true,
                Ok(_) => {}
                Err(ProviderError::Truncated(_)) => saw_truncated = true,
                Err(other) => panic!("expected Truncated for {path}, got {other:?}"),
            }
        }
        assert!(saw_truncated, "{path}: expected ProviderError::Truncated");
        assert!(
            !saw_tool_call,
            "{path}: must NOT emit corrupted/partial ToolCall on mid-stream EOF"
        );
        assert!(
            !saw_finish,
            "{path}: must NOT emit Finish(ToolCalls) on mid-stream EOF"
        );
    }
}

#[tokio::test]
async fn gemini_eof_after_function_call_without_finish_reason_returns_truncated() {
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(|| async {
            // Function call arrives without finishReason before TCP EOF.
            sse_response(vec![Bytes::from_static(
                b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"wx__get_weather\",\"args\":{\"city\":\"Paris\"}}}]}}]}\n\n",
            )])
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-trunc")),
    )
    .expect("build gemini");

    let req = ChatRequest::new(
        "gemini-2.5-pro",
        vec![user_msg(ConversationId::new(), "weather?")],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");

    let mut saw_finish = false;
    let mut saw_truncated = false;
    while let Some(item) = stream.next().await {
        match item {
            Ok(StreamPart::Finish(_)) => saw_finish = true,
            Ok(_) => {}
            Err(ProviderError::Truncated(_)) => saw_truncated = true,
            Err(other) => panic!("expected Truncated, got {other:?}"),
        }
    }
    assert!(saw_truncated, "expected ProviderError::Truncated");
    assert!(
        !saw_finish,
        "must NOT emit Finish(ToolCalls) when finishReason is absent"
    );
}

#[tokio::test]
async fn synthetic_call_ids_are_unique_across_turns_and_preserve_gemini3_thought_signatures() {
    let gem_turn = Arc::new(AtomicUsize::new(0));
    let gem_turn_srv = Arc::clone(&gem_turn);
    let gem_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let gem_bodies_srv = Arc::clone(&gem_bodies);

    let app = Router::new()
        .route(
            "/v1beta/models/{model_action}",
            post(move |body: String| {
                let turn = Arc::clone(&gem_turn_srv);
                let bodies = Arc::clone(&gem_bodies_srv);
                async move {
                    bodies
                        .lock()
                        .await
                        .push(serde_json::from_str(&body).expect("json"));
                    match turn.fetch_add(1, Ordering::SeqCst) {
                        0 => sse_response(vec![Bytes::from_static(
                            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"fs__read\",\"args\":{\"path\":\"a.rs\"}},\"thoughtSignature\":\"sig_round_1\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                        )]),
                        1 => sse_response(vec![Bytes::from_static(
                            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"fs__read\",\"args\":{\"path\":\"b.rs\"}},\"thoughtSignature\":\"sig_round_2\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                        )]),
                        _ => sse_response(vec![Bytes::from_static(
                            b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All done.\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                        )]),
                    }
                }
            }),
        )
        .route(
            "/openai/chat/completions",
            post(|| async {
                sse_response(vec![Bytes::from_static(concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"type\":\"function\",\"function\":{\"name\":\"fs__read\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n"
                ).as_bytes())])
            }),
        )
        .route(
            "/anthropic/v1/messages",
            post(|| async {
                sse_response(vec![Bytes::from_static(concat!(
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"name\":\"fs__read\",\"input\":{}}}\n\n",
                    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                ).as_bytes())])
            }),
        );

    let base = spawn_mock(app).await;
    let gem = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-gem3-test")),
    )
    .expect("build gemini");

    let conv_id = ConversationId::new();
    let tool_spec = McpToolSpec {
        server_id: "fs".into(),
        name: "read".into(),
        description: "Read file".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ..McpToolSpec::default()
    };
    let u1 = user_msg(conv_id, "read a.rs and b.rs");

    // Round 1
    let mut s1 = gem
        .stream_chat(
            ChatRequest::new("gemini-3-pro", vec![u1.clone()], ModelParams::default())
                .with_tools(vec![tool_spec.clone()]),
            CancellationToken::new(),
        )
        .await
        .expect("round 1");
    let mut r1_call = None;
    while let Some(part) = s1.next().await {
        if let StreamPart::ToolCall {
            provider_call_id,
            provider_state,
            ..
        } = part.expect("ok")
        {
            r1_call = Some((provider_call_id, provider_state));
        }
    }
    let (cid1, state1) = r1_call.expect("round 1 call");
    assert!(cid1.starts_with("shale_call_"), "got {cid1}");
    assert!(cid1.len() <= 40, "id too long: {cid1}");

    let mut asst1 = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::Google,
        "gemini-3-pro",
        "",
        MessageStatus::Complete,
    );
    asst1.reasoning_origin = gem.reasoning_origin();
    let mut rec1 = ToolCallRecord::pending("fs", "read", json!({"path": "a.rs"}));
    rec1.provider_call_id = Some(cid1.clone());
    rec1.approval = ToolApprovalState::Approved;
    rec1.output = Some(ToolCallOutput {
        content: "contents of a".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    asst1.tool_calls.push(rec1);

    let mut replay_state = HashMap::new();
    replay_state.insert(cid1.clone(), state1.expect("state1"));

    // Round 2
    let mut s2 = gem
        .stream_chat(
            ChatRequest::new(
                "gemini-3-pro",
                vec![u1.clone(), asst1.clone()],
                ModelParams::default(),
            )
            .with_tools(vec![tool_spec.clone()])
            .with_replay_state(replay_state.clone()),
            CancellationToken::new(),
        )
        .await
        .expect("round 2");
    let mut r2_call = None;
    while let Some(part) = s2.next().await {
        if let StreamPart::ToolCall {
            provider_call_id,
            provider_state,
            ..
        } = part.expect("ok")
        {
            r2_call = Some((provider_call_id, provider_state));
        }
    }
    let (cid2, state2) = r2_call.expect("round 2 call");
    assert!(cid2.starts_with("shale_call_"), "got {cid2}");
    assert_ne!(
        cid1, cid2,
        "consecutive turns must synthesize distinct call IDs"
    );

    let mut asst2 = Message::assistant(
        conv_id,
        Some(asst1.id),
        ProviderKind::Google,
        "gemini-3-pro",
        "",
        MessageStatus::Complete,
    );
    asst2.reasoning_origin = gem.reasoning_origin();
    let mut rec2 = ToolCallRecord::pending("fs", "read", json!({"path": "b.rs"}));
    rec2.provider_call_id = Some(cid2.clone());
    rec2.approval = ToolApprovalState::Approved;
    rec2.output = Some(ToolCallOutput {
        content: "contents of b".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    asst2.tool_calls.push(rec2);

    replay_state.insert(cid2.clone(), state2.expect("state2"));

    // Round 3: verify both Round 1 and Round 2 thoughtSignatures replay cleanly without collision.
    let mut s3 = gem
        .stream_chat(
            ChatRequest::new(
                "gemini-3-pro",
                vec![u1, asst1, asst2],
                ModelParams::default(),
            )
            .with_tools(vec![tool_spec])
            .with_replay_state(replay_state),
            CancellationToken::new(),
        )
        .await
        .expect("round 3");
    let mut text = String::new();
    while let Some(part) = s3.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "All done.");

    let bodies = gem_bodies.lock().await;
    let round3_contents = &bodies[2]["contents"];
    assert_eq!(round3_contents[1]["role"], "model");
    assert_eq!(
        round3_contents[1]["parts"][0]["thoughtSignature"],
        "sig_round_1"
    );
    assert!(
        round3_contents[1]["parts"][0]["functionCall"]
            .get("id")
            .is_none()
    );
    assert_eq!(round3_contents[3]["role"], "model");
    assert_eq!(
        round3_contents[3]["parts"][0]["thoughtSignature"],
        "sig_round_2"
    );
    assert!(
        round3_contents[3]["parts"][0]["functionCall"]
            .get("id")
            .is_none()
    );

    // Also verify OpenAI and Anthropic synthesize unique IDs across consecutive turns.
    let openai = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/openai")),
        Some(SecretKey::new("sk-test")),
    )
    .expect("build openai");
    let anthropic = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/anthropic")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .expect("build anthropic");

    let mut all_ids = HashSet::from([cid1, cid2]);
    for _ in 0..2 {
        let mut so = openai
            .stream_chat(
                ChatRequest::new(
                    "gpt-4.1",
                    vec![user_msg(conv_id, "hi")],
                    ModelParams::default(),
                ),
                CancellationToken::new(),
            )
            .await
            .expect("openai stream");
        while let Some(part) = so.next().await {
            if let StreamPart::ToolCall {
                provider_call_id, ..
            } = part.expect("ok")
            {
                assert!(provider_call_id.starts_with("shale_call_"));
                assert!(all_ids.insert(provider_call_id), "duplicate OpenAI ID");
            }
        }
        let mut sa = anthropic
            .stream_chat(
                ChatRequest::new(
                    "claude-sonnet-4-5-20250929",
                    vec![user_msg(conv_id, "hi")],
                    ModelParams::default(),
                ),
                CancellationToken::new(),
            )
            .await
            .expect("anthropic stream");
        while let Some(part) = sa.next().await {
            if let StreamPart::ToolCall {
                provider_call_id, ..
            } = part.expect("ok")
            {
                assert!(provider_call_id.starts_with("shale_call_"));
                assert!(all_ids.insert(provider_call_id), "duplicate Anthropic ID");
            }
        }
    }
    assert_eq!(all_ids.len(), 6);
}

#[tokio::test]
async fn openai_split_and_repeated_function_name_deltas() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let sse = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_split\",\"type\":\"function\",\"function\":{\"name\":\"fs__\",\"arguments\":\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_rep\",\"type\":\"function\",\"function\":{\"name\":\"fs__list_dir\",\"arguments\":\"{\\\"dir\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"name\":\"fs__list_dir\",\"arguments\":\"\\\".\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            sse_response(vec![Bytes::from_static(sse.as_bytes())])
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test-split-name")),
    )
    .expect("build openai");

    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "gpt-4.1",
                vec![user_msg(ConversationId::new(), "inspect")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream");

    let mut calls = Vec::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::ToolCall {
            provider_call_id,
            name,
            arguments,
            ..
        } = part.expect("ok")
        {
            calls.push((provider_call_id, name, arguments));
        }
    }
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "call_split");
    assert_eq!(calls[0].1, "fs__read_file");
    assert_eq!(calls[0].2, json!({"path": "a.rs"}));
    assert_eq!(calls[1].0, "call_rep");
    assert_eq!(calls[1].1, "fs__list_dir");
    assert_eq!(calls[1].2, json!({"dir": "."}));
}
