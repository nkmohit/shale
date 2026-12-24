use super::*;

#[tokio::test]
async fn anthropic_interleaved_thinking_and_content_block_start_input() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let turn = Arc::new(AtomicUsize::new(0));
    let turn_srv = Arc::clone(&turn);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let captured = Arc::clone(&captured_srv);
            let turn = Arc::clone(&turn_srv);
            async move {
                captured
                    .lock()
                    .await
                    .push(serde_json::from_str(&body).expect("json"));
                match turn.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        // Interleaved: thinking_0 -> tool_use_0 (using content_block.input with
                        // zero input_json_delta) -> thinking_1 -> tool_use_1 (using delta JSON).
                        let sse = concat!(
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"First thought\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_0\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"fs__read\",\"input\":{\"path\":\"lib.rs\",\"line\":42}}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Second thought\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_1\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":3,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_2\",\"name\":\"fs__read\",\"input\":{}}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":3,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"main.rs\\\"}\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":3}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                        );
                        sse_response(vec![Bytes::from_static(sse.as_bytes())])
                    }
                    _ => {
                        let sse = concat!(
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Done\"}}\n\n",
                            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                        );
                        sse_response(vec![Bytes::from_static(sse.as_bytes())])
                    }
                }
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-interleaved")),
    )
    .expect("build anthropic");

    let conv_id = ConversationId::new();
    let u1 = user_msg(conv_id, "read both files");
    let tool_spec = McpToolSpec {
        server_id: "fs".into(),
        name: "read".into(),
        description: "Read file".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ..McpToolSpec::default()
    };

    let mut s1 = provider
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-5-20250929",
                vec![u1.clone()],
                ModelParams::default(),
            )
            .with_tools(vec![tool_spec.clone()]),
            CancellationToken::new(),
        )
        .await
        .expect("turn 1");

    let mut calls = Vec::new();
    while let Some(part) = s1.next().await {
        if let StreamPart::ToolCall {
            provider_call_id,
            name,
            arguments,
            provider_state,
        } = part.expect("ok")
        {
            calls.push((provider_call_id, name, arguments, provider_state));
        }
    }
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "toolu_1");
    assert_eq!(calls[0].2, json!({"path": "lib.rs", "line": 42}));
    let state0 = calls[0].3.clone().expect("thinking_0 state");
    assert_eq!(state0["thinking_blocks"][0]["signature"], "sig_0");

    assert_eq!(calls[1].0, "toolu_2");
    assert_eq!(calls[1].2, json!({"path": "main.rs"}));
    let state1 = calls[1].3.clone().expect("thinking_1 state");
    assert_eq!(state1["thinking_blocks"][0]["signature"], "sig_1");

    // Turn 2: replay assistant message with both tool calls and verify exact interleaved order.
    let mut asst = Message::assistant(
        conv_id,
        Some(u1.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-5-20250929",
        "",
        MessageStatus::Complete,
    );
    asst.reasoning_origin = provider.reasoning_origin();
    for (cid, args, out_text) in [
        ("toolu_1", json!({"path": "lib.rs", "line": 42}), "lib"),
        ("toolu_2", json!({"path": "main.rs"}), "main"),
    ] {
        let mut rec = ToolCallRecord::pending("fs", "read", args);
        rec.provider_call_id = Some(cid.into());
        rec.approval = ToolApprovalState::Approved;
        rec.output = Some(ToolCallOutput {
            content: out_text.into(),
            is_error: false,
            structured_content: None,
            parts: Vec::new(),
        });
        asst.tool_calls.push(rec);
    }

    let mut replay_state = HashMap::new();
    replay_state.insert("toolu_1".to_owned(), state0);
    replay_state.insert("toolu_2".to_owned(), state1);

    let mut s2 = provider
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-5-20250929",
                vec![u1, asst],
                ModelParams::default(),
            )
            .with_tools(vec![tool_spec])
            .with_replay_state(replay_state),
            CancellationToken::new(),
        )
        .await
        .expect("turn 2");
    while let Some(part) = s2.next().await {
        let _ = part.expect("ok");
    }

    let bodies = captured.lock().await;
    let content = bodies[1]["messages"][1]["content"]
        .as_array()
        .expect("assistant content blocks");
    assert_eq!(content.len(), 4);
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["signature"], "sig_0");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "toolu_1");
    assert_eq!(content[2]["type"], "thinking");
    assert_eq!(content[2]["signature"], "sig_1");
    assert_eq!(content[3]["type"], "tool_use");
    assert_eq!(content[3]["id"], "toolu_2");
}

// ============================================================================
// Issue #50: Wire compatibility, schema sanitization, thinking/422 retries,
// DeepSeek cache hits, <think> bypass, and model-discovery pagination
// ============================================================================

#[tokio::test]
async fn anthropic_bounded_400_retry_thinking_then_temp_top_p_preserves_temperature() {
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
                let parsed: Value = serde_json::from_str(&body).expect("json");
                bodies.lock().await.push(parsed.clone());
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert!(parsed.get("thinking").is_some());
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking is not supported for this model"}}"#,
                        )
                            .into_response()
                    }
                    1 => {
                        assert!(parsed.get("thinking").is_none());
                        assert!(parsed.get("temperature").is_some());
                        assert!(parsed.get("top_p").is_some());
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"type":"error","error":{"type":"invalid_request_error","message":"temperature and top_p cannot both be specified for this model"}}"#,
                        )
                            .into_response()
                    }
                    _ => sse_response(vec![Bytes::from_static(concat!(
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ).as_bytes())]),
                }
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-retry")),
    )
    .expect("build anthropic");

    let req = ChatRequest::new(
        "claude-sonnet-4-5-20250929",
        vec![user_msg(ConversationId::new(), "hello")],
        ModelParams {
            temperature: Some(0.6),
            top_p: Some(0.9),
            reasoning_effort: Some(ReasoningEffort::Low),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("3rd attempt succeeds");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "ok");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 3);
    assert!(bodies[2].get("thinking").is_none());
    assert!(bodies[2].get("top_p").is_none());
    let temp = bodies[2]["temperature"]
        .as_f64()
        .expect("temperature preserved");
    assert!((temp - 0.6).abs() < 1e-6);
}

#[tokio::test]
async fn gemini_contents_drops_leading_model_and_handles_empty_history() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);

    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(move |body: String| {
            let captured = Arc::clone(&captured_srv);
            async move {
                captured
                    .lock()
                    .await
                    .push(serde_json::from_str(&body).expect("json"));
                sse_response(vec![Bytes::from_static(
                    b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                )])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-contents")),
    )
    .expect("build gemini");

    let conv_id = ConversationId::new();
    // 1. Leading model turn before first user turn
    let leading_model = Message::assistant(
        conv_id,
        None,
        ProviderKind::Google,
        "gemini-2.5-pro",
        "stale greeting",
        MessageStatus::Complete,
    );
    let real_user = user_msg(conv_id, "actual question");
    let mut s1 = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-2.5-pro",
                vec![leading_model, real_user],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("leading model");
    while let Some(part) = s1.next().await {
        let _ = part.expect("ok");
    }

    // 2. Empty / system-only history
    let mut s2 = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-2.5-pro",
                vec![],
                ModelParams {
                    system_prompt: Some("System only.".into()),
                    ..ModelParams::default()
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("empty history");
    while let Some(part) = s2.next().await {
        let _ = part.expect("ok");
    }

    // 3. Empty user message text
    let mut s3 = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-2.5-pro",
                vec![user_msg(conv_id, "")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("empty user text");
    while let Some(part) = s3.next().await {
        let _ = part.expect("ok");
    }

    let bodies = captured.lock().await;
    assert_eq!(bodies.len(), 3);

    // Leading model turn was dropped
    let c0 = bodies[0]["contents"].as_array().expect("contents");
    assert_eq!(c0.len(), 1);
    assert_eq!(c0[0]["role"], "user");
    assert_eq!(c0[0]["parts"][0]["text"], "actual question");

    // Empty history synthesized a valid leading user turn with non-empty text
    let c1 = bodies[1]["contents"].as_array().expect("contents");
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0]["role"], "user");
    assert!(
        !c1[0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .trim()
            .is_empty()
    );

    // Empty user message emitted a non-empty placeholder text part
    let c2 = bodies[2]["contents"].as_array().expect("contents");
    assert_eq!(c2[0]["role"], "user");
    assert!(
        !c2[0]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .trim()
            .is_empty()
    );
}

#[test]
fn gemini_sanitize_openapi_schema_array_items_nested_objects_and_required_filtering() {
    let schema = json!({
        "type": "object",
        "properties": {
            "tags": {
                "type": "array",
                "description": "Tag list without items"
            },
            "meta": {
                "type": "object",
                "required": ["undeclared"]
            },
            "name": {
                "type": "string"
            }
        },
        "required": ["name", "nonexistent", "name"]
    });

    let out = sanitize_openapi_schema(&schema);
    assert_eq!(out["properties"]["tags"]["type"], "array");
    assert_eq!(out["properties"]["tags"]["items"]["type"], "string");
    assert_eq!(out["properties"]["meta"]["type"], "object");
    assert_eq!(out["properties"]["meta"]["properties"], json!({}));
    assert!(out["properties"]["meta"].get("required").is_none());
    assert_eq!(out["required"], json!(["name"]));
}

#[tokio::test]
async fn gemini_thinking_fallback_loops_budget_to_level_to_disabled() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);

    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(move |body: String| {
            let attempts = Arc::clone(&attempts_srv);
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("json");
                bodies.lock().await.push(parsed.clone());
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        assert!(
                            parsed["generationConfig"]["thinkingConfig"]
                                .get("thinkingBudget")
                                .is_some()
                        );
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"error":{"code":400,"message":"Invalid JSON payload: Unknown name \"thinkingBudget\""}}"#,
                        )
                            .into_response()
                    }
                    1 => {
                        assert!(
                            parsed["generationConfig"]["thinkingConfig"]
                                .get("thinkingLevel")
                                .is_some()
                        );
                        (
                            StatusCode::BAD_REQUEST,
                            r#"{"error":{"code":400,"message":"Invalid JSON payload: Unknown name \"thinkingLevel\""}}"#,
                        )
                            .into_response()
                    }
                    _ => sse_response(vec![Bytes::from_static(
                        b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                    )]),
                }
            }
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-loop")),
    )
    .expect("build gemini");

    let req = ChatRequest::new(
        "gemini-2.5-pro",
        vec![user_msg(ConversationId::new(), "think")],
        ModelParams {
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..ModelParams::default()
        },
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("fallback succeeds");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "done");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);

    let bodies = bodies.lock().await;
    assert!(
        bodies[2]
            .get("generationConfig")
            .and_then(|gc| gc.get("thinkingConfig"))
            .is_none()
    );
}

/// Gemini 3 and newer take `thinkingLevel` on the first request and reject replayed function calls
/// without a `thoughtSignature`. Gemini 2.5 takes `thinkingBudget` and accepts unsigned calls.
#[tokio::test]
async fn gemini_generation_selects_thinking_field_and_unsigned_tool_replay() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bodies_srv = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(move |body: String| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                bodies
                    .lock()
                    .await
                    .push(serde_json::from_str(&body).expect("json"));
                sse_response(vec![Bytes::from_static(
                    b"data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                )])
            }
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-generation")),
    )
    .expect("build gemini");

    for (model, gemini_3_or_newer) in [
        ("gemini-2.5-flash", false),
        ("gemini-3-pro", true),
        ("gemini-4-hydrogen", true),
        ("gemini-5-future", true),
    ] {
        bodies.lock().await.clear();

        // History from another model, so the tool round has no signature to replay.
        let conv = ConversationId::new();
        let question = user_msg(conv, "Weather in Paris?");
        let mut answer = Message::assistant(
            conv,
            Some(question.id),
            ProviderKind::Google,
            "gemini-2.5-pro",
            "",
            MessageStatus::Complete,
        );
        let mut call = ToolCallRecord::pending("wx", "get_weather", json!({"city": "Paris"}));
        call.provider_call_id = Some("call_w1".into());
        call.approval = ToolApprovalState::Approved;
        call.output = Some(ToolCallOutput {
            content: "22C sunny".into(),
            is_error: false,
            structured_content: None,
            parts: Vec::new(),
        });
        answer.tool_calls.push(call);

        let req = ChatRequest::new(
            model,
            vec![question, answer, user_msg(conv, "And tomorrow?")],
            ModelParams {
                reasoning_effort: Some(ReasoningEffort::High),
                ..ModelParams::default()
            },
        );
        let mut stream = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .expect("stream");
        while let Some(part) = stream.next().await {
            part.expect("part");
        }

        let bodies = bodies.lock().await;
        assert_eq!(bodies.len(), 1, "{model} must succeed on the first request");
        let body = &bodies[0];

        let thinking = &body["generationConfig"]["thinkingConfig"];
        let contents = body["contents"].to_string();
        if gemini_3_or_newer {
            assert_eq!(thinking["thinkingLevel"], "high", "{model}");
            assert!(thinking.get("thinkingBudget").is_none(), "{model}");
            assert!(!contents.contains("functionCall"), "{model}: {contents}");
            assert!(
                !contents.contains("functionResponse"),
                "{model}: {contents}"
            );
            assert!(contents.contains("<tool_result"), "{model}: {contents}");
        } else {
            assert_eq!(thinking["thinkingBudget"], 24_576, "{model}");
            assert!(thinking.get("thinkingLevel").is_none(), "{model}");
            assert!(contents.contains("functionCall"), "{model}: {contents}");
            assert!(contents.contains("functionResponse"), "{model}: {contents}");
        }
        assert!(contents.contains("22C sunny"), "{model}: {contents}");
    }
}
