use super::*;

#[tokio::test]
async fn anthropic_full_sse_thinking_signature_tool_use_cache_accounting_and_replay() {
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_bodies);

    let app = Router::new()
        .route(
            "/v1/messages",
            post(move |headers: HeaderMap, body: String| {
                let captured = Arc::clone(&captured_srv);
                async move {
                    assert_eq!(
                        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
                        Some("sk-ant-test-key")
                    );
                    assert_eq!(
                        headers
                            .get("anthropic-version")
                            .and_then(|v| v.to_str().ok()),
                        Some("2023-06-01")
                    );
                    assert!(headers.get("authorization").is_none());

                    let parsed: Value = serde_json::from_str(&body).expect("json");
                    let turn = {
                        let mut guard = captured.lock().await;
                        guard.push(parsed);
                        guard.len()
                    };

                    if turn == 1 {
                        let sse = concat!(
                            "event: message_start\n",
                            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5-20250929\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":100,\"cache_creation_input_tokens\":50,\"cache_read_input_tokens\":250,\"output_tokens\":1}}}\n\n",
                            "event: ping\n",
                            "data: {\"type\":\"ping\"}\n\n",
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me check \"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"the file.\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQB_sig_123\"}}\n\n",
                            "event: content_block_stop\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Reading now.\"}}\n\n",
                            "event: content_block_stop\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                            "event: content_block_start\n",
                            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"fs__read\",\"input\":{}}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
                            "event: content_block_delta\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.rs\\\"}\"}}\n\n",
                            "event: content_block_stop\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                            "event: message_delta\n",
                            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":88}}\n\n",
                            "event: message_stop\n",
                            "data: {\"type\":\"message_stop\"}\n\n"
                        );
                        sse_response(
                            sse.as_bytes()
                                .chunks(19)
                                .map(Bytes::copy_from_slice)
                                .collect(),
                        )
                    } else {
                        // Turn 2: mid-stream overloaded error inside HTTP 200!
                        let sse = concat!(
                            "event: message_start\n",
                            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                            "event: error\n",
                            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n"
                        );
                        sse_response(vec![Bytes::from_static(sse.as_bytes())])
                    }
                }
            }),
        )
        .route(
            "/v1/models",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                if params.get("after_id").map(String::as_str) == Some("claude-sonnet-4-5-20250929") {
                    axum::Json(json!({
                        "data": [{"id": "claude-haiku-4-5-20251001", "display_name": "Claude Haiku 4.5"}],
                        "has_more": false,
                        "last_id": "claude-haiku-4-5-20251001"
                    }))
                } else {
                    axum::Json(json!({
                        "data": [{"id": "claude-sonnet-4-5-20250929", "display_name": "Claude Sonnet 4.5"}],
                        "has_more": true,
                        "last_id": "claude-sonnet-4-5-20250929"
                    }))
                }
            }),
        );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test-key")),
    )
    .expect("build anthropic");

    // Verify paginated /v1/models
    let models = provider.list_models().await.expect("list_models");
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "claude-sonnet-4-5-20250929");
    assert_eq!(models[1].id, "claude-haiku-4-5-20251001");

    // Turn 1: thinking + signature + text + tool_use + cache accounting
    let conv_id = ConversationId::new();
    let user_msg = Message::user(conv_id, None, "read a.rs");
    let tool_spec = McpToolSpec {
        server_id: "fs".into(),
        name: "read".into(),
        description: "Read file".into(),
        input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        ..McpToolSpec::default()
    };
    let req = ChatRequest::new(
        "claude-sonnet-4-5-20250929",
        vec![user_msg.clone()],
        ModelParams {
            temperature: Some(0.7),
            reasoning_effort: Some(ReasoningEffort::Low),
            system_prompt: Some("Be concise.".into()),
            ..ModelParams::default()
        },
    )
    .with_tools(vec![tool_spec.clone()]);

    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");
    let mut reasoning = String::new();
    let mut text = String::new();
    let mut tool_call = None;
    let mut usage = None;
    let mut finish = None;
    while let Some(part) = stream.next().await {
        match part.expect("ok") {
            StreamPart::Reasoning(r) => reasoning.push_str(&r),
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Refusal(r) => panic!("unexpected refusal: {r}"),
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                provider_state,
            } => {
                tool_call = Some((provider_call_id, name, arguments, provider_state));
            }
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::Image(_) => panic!("unexpected image"),
            StreamPart::WebResults => panic!("unexpected web results"),
            StreamPart::WebCitation(page) => panic!("unexpected citation: {page:?}"),
            StreamPart::ReplayState { state, .. } => panic!("unexpected replay state: {state}"),
            StreamPart::TextWasReasoning | StreamPart::Progress => {}
        }
    }

    assert_eq!(reasoning, "Let me check the file.");
    assert_eq!(text, "Reading now.");
    let (cid, tname, targs, pstate) = tool_call.expect("tool call");
    assert_eq!(cid, "toolu_01");
    assert_eq!(tname, "fs__read");
    assert_eq!(targs, json!({"path": "a.rs"}));
    let pstate = pstate.expect("thinking replay state");
    assert_eq!(pstate["thinking_blocks"][0]["signature"], "EqQB_sig_123");

    // Critical cache accounting check: input_tokens = 100 + 50 + 250 = 400; cached = 250; cache_creation = 50
    let usage = usage.expect("usage");
    assert_eq!(usage.input_tokens, 400);
    assert_eq!(usage.cached_tokens, 250);
    assert_eq!(usage.cache_creation_tokens, 50);
    assert_eq!(usage.output_tokens, 88);
    assert_eq!(finish, Some(FinishReason::ToolCalls));

    // Verify Turn 1 request omitted temperature (thinking enabled) and sent top-level system
    {
        let bodies = captured_bodies.lock().await;
        assert_eq!(bodies[0]["system"][0]["text"], "Be concise.");
        assert!(bodies[0].get("temperature").is_none());
        assert_eq!(bodies[0]["thinking"]["type"], "enabled");
        assert!(
            bodies[0]["max_tokens"].as_u64().unwrap()
                > bodies[0]["thinking"]["budget_tokens"].as_u64().unwrap()
        );
    }

    // Turn 2: replay assistant message with thinking signature + tool_result, verify mid-stream error
    let mut asst = Message::assistant(
        conv_id,
        Some(user_msg.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4-5-20250929",
        "Reading now.",
        MessageStatus::Complete,
    );
    asst.reasoning_origin = provider.reasoning_origin();
    let mut rec = ToolCallRecord::pending("fs", "read", json!({"path": "a.rs"}));
    rec.provider_call_id = Some(cid.clone());
    rec.approval = ToolApprovalState::Approved;
    rec.output = Some(ToolCallOutput {
        content: "fn main() {}".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    asst.tool_calls.push(rec);

    let mut replay_state = HashMap::new();
    replay_state.insert(cid, pstate);
    let req2 = ChatRequest::new(
        "claude-sonnet-4-5-20250929",
        vec![user_msg, asst],
        ModelParams::default(),
    )
    .with_tools(vec![tool_spec])
    .with_replay_state(replay_state);

    let mut stream2 = provider
        .stream_chat(req2, CancellationToken::new())
        .await
        .expect("stream2");
    let err = stream2
        .next()
        .await
        .expect("error item")
        .expect_err("mid-stream overloaded error");
    assert!(
        matches!(
            err,
            ProviderError::Overloaded {
                status: None,
                retry_after_secs: None,
                ..
            }
        ),
        "got {err:?}"
    );

    // Verify Turn 2 replayed thinking block before tool_use and placed tool_result in a user turn
    let bodies = captured_bodies.lock().await;
    assert_eq!(bodies[1]["messages"][1]["role"], "assistant");
    assert_eq!(bodies[1]["messages"][1]["content"][0]["type"], "thinking");
    assert_eq!(
        bodies[1]["messages"][1]["content"][0]["signature"],
        "EqQB_sig_123"
    );
    assert_eq!(bodies[1]["messages"][1]["content"][2]["type"], "tool_use");
    assert_eq!(bodies[1]["messages"][2]["role"], "user");
    assert_eq!(
        bodies[1]["messages"][2]["content"][0]["type"],
        "tool_result"
    );
    assert_eq!(
        bodies[1]["messages"][2]["content"][0]["tool_use_id"],
        "toolu_01"
    );
}

#[tokio::test]
async fn gemini_crlf_sse_thought_function_call_usage_and_no_key_in_uri() {
    let seen_uris: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_uris_s = Arc::clone(&seen_uris);
    let seen_bodies_s = Arc::clone(&seen_bodies);
    let seen_uris_m = Arc::clone(&seen_uris);

    let app = Router::new()
        .route(
            "/v1beta/models/{model_action}",
            post(move |uri: Uri, headers: HeaderMap, body: String| {
                let seen_uris = Arc::clone(&seen_uris_s);
                let seen_bodies = Arc::clone(&seen_bodies_s);
                async move {
                    let uri_str = uri.to_string();
                    assert!(
                        !uri_str.contains("key="),
                        "API key MUST NEVER appear in Gemini URI: {uri_str}"
                    );
                    assert_eq!(uri.query(), Some("alt=sse"));
                    assert_eq!(
                        headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                        Some("AIza-test-gemini-secret")
                    );
                    seen_uris.lock().await.push(uri_str);
                    seen_bodies
                        .lock()
                        .await
                        .push(serde_json::from_str(&body).expect("json"));

                    // CRLF-separated SSE chunks with thought, text, functionCall+thoughtSignature,
                    // and cumulative usageMetadata (no [DONE], ends on EOF).
                    let sse = concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Thinking about Paris\",\"thought\":true}]}}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":5,\"thoughtsTokenCount\":12}}\r\n\r\n",
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Checking weather.\"},{\"functionCall\":{\"name\":\"wx__get_weather\",\"args\":{\"city\":\"Paris\"}},\"thoughtSignature\":\"sig_gem_xyz\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":18,\"thoughtsTokenCount\":15,\"cachedContentTokenCount\":4}}\r\n\r\n"
                    );
                    let chunks: Vec<Bytes> = sse
                        .as_bytes()
                        .chunks(23)
                        .map(Bytes::copy_from_slice)
                        .collect();
                    sse_response(chunks)
                }
            }),
        )
        .route(
            "/v1beta/models",
            get(move |uri: Uri, headers: HeaderMap| {
                let seen_uris = Arc::clone(&seen_uris_m);
                async move {
                    let uri_str = uri.to_string();
                    assert!(!uri_str.contains("key="));
                    assert_eq!(
                        headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()),
                        Some("AIza-test-gemini-secret")
                    );
                    seen_uris.lock().await.push(uri_str);
                    axum::Json(json!({
                        "models": [
                            {
                                "name": "models/gemini-2.5-pro",
                                "displayName": "Gemini 2.5 Pro",
                                "inputTokenLimit": 1048576,
                                "outputTokenLimit": 65536,
                                "supportedGenerationMethods": ["generateContent", "countTokens"],
                                "thinking": true
                            },
                            {
                                "name": "models/text-embedding-004",
                                "supportedGenerationMethods": ["embedContent"]
                            }
                        ]
                    }))
                }
            }),
        );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-gemini-secret")),
    )
    .expect("build gemini");

    let models = provider.list_models().await.expect("list_models");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "gemini-2.5-pro");
    assert!(models[0].supports_reasoning);

    let tool_spec = McpToolSpec {
        server_id: "wx".into(),
        name: "get_weather".into(),
        description: "Get weather".into(),
        input_schema: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": { "city": { "type": "string" } },
            "required": ["city"]
        }),
        ..McpToolSpec::default()
    };
    let req = ChatRequest::new(
        "gemini-2.5-pro",
        vec![sample_user_msg("Weather in Paris?")],
        ModelParams {
            system_prompt: Some("Use tools.".into()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..ModelParams::default()
        },
    )
    .with_tools(vec![tool_spec]);

    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");
    let mut reasoning = String::new();
    let mut text = String::new();
    let mut call = None;
    let mut usage = None;
    let mut finish = None;
    while let Some(part) = stream.next().await {
        match part.expect("ok") {
            StreamPart::Reasoning(r) => reasoning.push_str(&r),
            StreamPart::Text(t) => text.push_str(&t),
            StreamPart::Refusal(r) => panic!("unexpected refusal: {r}"),
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                provider_state,
            } => call = Some((provider_call_id, name, arguments, provider_state)),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::Image(_) => panic!("unexpected image"),
            StreamPart::WebResults => panic!("unexpected web results"),
            StreamPart::WebCitation(page) => panic!("unexpected citation: {page:?}"),
            StreamPart::ReplayState { state, .. } => panic!("unexpected replay state: {state}"),
            StreamPart::TextWasReasoning | StreamPart::Progress => {}
        }
    }

    assert_eq!(reasoning, "Thinking about Paris");
    assert_eq!(text, "Checking weather.");
    let (_cid, name, args, state) = call.expect("functionCall");
    assert_eq!(name, "wx__get_weather");
    assert_eq!(args, json!({"city": "Paris"}));
    assert_eq!(state.unwrap()["thoughtSignature"], "sig_gem_xyz");

    // Cumulative usage: output = candidates(18) + thoughts(15) = 33
    let usage = usage.expect("usage");
    assert_eq!(usage.input_tokens, 20);
    assert_eq!(usage.output_tokens, 33);
    assert_eq!(usage.reasoning_tokens, 15);
    assert_eq!(usage.cached_tokens, 4);
    assert_eq!(finish, Some(FinishReason::ToolCalls));

    let bodies = seen_bodies.lock().await;
    let params_schema = &bodies[0]["tools"][0]["functionDeclarations"][0]["parameters"];
    assert!(params_schema.get("$schema").is_none());
    assert!(params_schema.get("additionalProperties").is_none());
    assert_eq!(
        bodies[0]["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
}

#[tokio::test]
async fn fallback_catalogs_for_missing_keys_and_gemini_signature_replay() {
    let ant =
        build_provider(&ProviderConfig::for_kind(ProviderKind::Anthropic), None).expect("build");
    assert!(!ant.list_models().await.expect("fallback").is_empty());

    let gem = build_provider(&ProviderConfig::for_kind(ProviderKind::Google), None).expect("build");
    assert!(!gem.list_models().await.expect("fallback").is_empty());

    // Verify Gemini replays thoughtSignature on functionCall and wraps functionResponse as JSON object.
    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_srv = Arc::clone(&captured);
    let app = Router::new().route(
        "/v1beta/models/{model_action}",
        post(move |body: String| {
            let captured = Arc::clone(&captured_srv);
            async move {
                *captured.lock().await = Some(serde_json::from_str(&body).expect("json"));
                let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"It is sunny.\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n";
                sse_response(vec![Bytes::from_static(sse.as_bytes())])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let gem = build_provider(
        &provider_cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-replay-secret")),
    )
    .expect("build");

    let conv_id = ConversationId::new();
    let user_msg = Message::user(conv_id, None, "Weather?");
    let mut asst = Message::assistant(
        conv_id,
        Some(user_msg.id),
        ProviderKind::Google,
        "gemini-3-pro",
        "",
        MessageStatus::Complete,
    );
    asst.reasoning_origin = gem.reasoning_origin();
    let mut tc = ToolCallRecord::pending("wx", "get_weather", json!({"city": "Paris"}));
    tc.provider_call_id = Some("call_g1".into());
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "22C sunny".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    asst.tool_calls.push(tc);

    let mut replay = HashMap::new();
    replay.insert("call_g1".into(), json!({"thoughtSignature": "sig_g3_999"}));

    let req = ChatRequest::new("gemini-3-pro", vec![user_msg, asst], ModelParams::default())
        .with_replay_state(replay);

    let mut stream = gem
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("ok") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "It is sunny.");

    let sent = captured.lock().await.clone().expect("captured");
    assert_eq!(sent["contents"][1]["role"], "model");
    assert_eq!(
        sent["contents"][1]["parts"][0]["thoughtSignature"],
        "sig_g3_999"
    );
    assert_eq!(
        sent["contents"][1]["parts"][0]["functionCall"]["name"],
        "wx__get_weather"
    );
    assert_eq!(sent["contents"][2]["role"], "user");
    assert_eq!(
        sent["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
        shale_core::OutsideText {
            origin: shale_core::TextOrigin::ToolResult,
            name: "get_weather",
            text: "22C sunny",
        }
        .framed()
    );
}

#[tokio::test]
async fn anthropic_never_emits_empty_text_blocks_and_guards_leading_assistant_turns() {
    use base64::Engine as _;
    use shale_core::ids::AttachmentId;
    use shale_core::tree::{Attachment, AttachmentKind};

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);

    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let captured_srv = Arc::clone(&captured_srv);
            async move {
                let parsed: Value = serde_json::from_str(&body).expect("valid json");
                captured_srv.lock().await.push(parsed);
                sse_response(vec![Bytes::from(concat!(
                    "event: message_start\n",
                    "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\n",
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ack\"}}\n\n",
                    "event: message_delta\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                    "event: message_stop\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                ))])
            }
        }),
    );

    let base = spawn_mock(app).await;
    let anthropic = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .expect("build anthropic");

    let conv = ConversationId::new();

    // Case 1: User message with empty content and an unencoded attachment -> non-empty placeholder, never "".
    let mut empty_user = Message::user(conv, None, "");
    empty_user.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "missing.bin".to_owned(),
        mime_type: "application/octet-stream".to_owned(),
        kind: AttachmentKind::File,
        size_bytes: 128,
        path: None,
        data_base64: None,
        blob_sha256: None,
    });

    let mut s = anthropic
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![empty_user],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("case 1 stream");
    while let Some(ev) = s.next().await {
        ev.expect("clean part");
    }

    // Case 2: User message with whitespace-only content and valid PNG image -> only image block, no empty text block.
    let mut img_only_user = Message::user(conv, None, "   ");
    img_only_user.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "pixel.png".to_owned(),
        mime_type: "image/png".to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: 4,
        path: None,
        data_base64: Some(base64::engine::general_purpose::STANDARD.encode(b"\x89PNG")),
        blob_sha256: None,
    });
    let mut s = anthropic
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![img_only_user],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("case 2 stream");
    while let Some(ev) = s.next().await {
        ev.expect("clean part");
    }

    // Case 3: Leading assistant turn (even with a tool call) followed by a user turn -> dropped cleanly.
    let mut leading_assistant = Message::assistant(
        conv,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Orphaned greeting",
        MessageStatus::Complete,
    );
    let mut tc = ToolCallRecord::pending("fs", "read", json!({"path": "a.txt"}));
    tc.provider_call_id = Some("call_orphan".to_owned());
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "file data".to_owned(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    leading_assistant.tool_calls.push(tc);
    let real_user = Message::user(conv, Some(leading_assistant.id), "Actual user question");

    let mut s = anthropic
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![leading_assistant, real_user],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("case 3 stream");
    while let Some(ev) = s.next().await {
        ev.expect("clean part");
    }

    // Case 4: History containing ONLY an assistant turn -> emits a valid leading user turn instead of assistant or [].
    let only_assistant = Message::assistant(
        conv,
        None,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        "Sole assistant message",
        MessageStatus::Complete,
    );
    let mut s = anthropic
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![only_assistant],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("case 4 stream");
    while let Some(ev) = s.next().await {
        ev.expect("clean part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 4);

    // Case 1 assertions: non-empty placeholder text block.
    let c1_msgs = reqs[0]["messages"].as_array().expect("messages array");
    assert_eq!(c1_msgs.len(), 1);
    assert_eq!(c1_msgs[0]["role"], "user");
    let c1_text = c1_msgs[0]["content"][0]["text"]
        .as_str()
        .expect("text block");
    assert!(!c1_text.trim().is_empty(), "text block must not be empty");
    assert_eq!(c1_text, "[empty message]");

    // Case 2 assertions: image block only, zero empty/whitespace text blocks.
    let c2_blocks = reqs[1]["messages"][0]["content"]
        .as_array()
        .expect("content blocks");
    assert_eq!(c2_blocks.len(), 1);
    assert_eq!(c2_blocks[0]["type"], "image");

    // Case 3 assertions: leading assistant + orphaned tool_result dropped; starts with user.
    let c3_msgs = reqs[2]["messages"].as_array().expect("messages array");
    assert_eq!(c3_msgs.len(), 1);
    assert_eq!(c3_msgs[0]["role"], "user");
    assert_eq!(c3_msgs[0]["content"].as_array().expect("blocks").len(), 1);
    assert_eq!(c3_msgs[0]["content"][0]["text"], "Actual user question");

    // Case 4 assertions: never empty array, never starts with assistant.
    let c4_msgs = reqs[3]["messages"].as_array().expect("messages array");
    assert_eq!(c4_msgs.len(), 1);
    assert_eq!(c4_msgs[0]["role"], "user");
    assert_eq!(c4_msgs[0]["content"][0]["text"], "[empty message]");
}

#[tokio::test]
async fn anthropic_cache_write_and_opus_4_8_coalesced_cost_billing() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let sse = concat!(
                "event: message_start\n",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_cw\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-opus-4-8\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":100000,\"cache_creation_input_tokens\":400000,\"cache_read_input_tokens\":200000,\"output_tokens\":1}}}\n\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Cached.\"}}\n\n",
                "event: content_block_stop\n",
                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":50000}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            );
            sse_response(vec![Bytes::from_static(sse.as_bytes())])
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-cache-write-test")),
    )
    .expect("build anthropic");

    let conv_id = ConversationId::new();
    let req = ChatRequest::new(
        "claude-opus-4-8",
        vec![Message::user(conv_id, None, "Summarize.")],
        ModelParams::default(),
    );
    let raw = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream_chat");
    let mut coalesced = coalesce_stream(
        raw,
        CoalesceConfig::new(ProviderKind::Anthropic, "claude-opus-4-8"),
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

    // Opus 4.8: 100k uncached ($5/M = $0.50) + 200k cache-read ($0.50/M = $0.10)
    //         + 400k cache-write ($6.25/M = $2.50) + 50k output ($25/M = $1.25) = $4.35.
    let cost = summary.cost_usd.expect("cost_usd");
    assert!((cost - 4.35).abs() < 1e-9, "expected $4.35, got {cost}");
}

/// Anthropic rejects an image over its limit, or one whose `media_type` does not match
/// the bytes, and replays make either failure permanent for the conversation.
#[tokio::test]
async fn anthropic_image_blocks_respect_size_limit_and_carry_the_sniffed_media_type() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use shale_core::ids::AttachmentId;
    use shale_core::tree::{Attachment, AttachmentKind};

    let limit = shale_providers::image_limits(ProviderKind::Anthropic).max_bytes;
    // The documented limit is 10 MB for the base64 text, not for the decoded bytes.
    assert_eq!(limit.div_ceil(3) * 4, 10_000_000);

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let app = Router::new()
        .route(
            "/v1/messages",
            post(move |body: String| {
                let captured_srv = Arc::clone(&captured_srv);
                async move {
                    let parsed = serde_json::from_str(&body).expect("valid json");
                    captured_srv.lock().await.push(parsed);
                    sse_response(vec![Bytes::from(
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                    )])
                }
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::disable());
    let base = spawn_mock(app).await;
    let anthropic = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .expect("build anthropic");

    for (size, accepted) in [(limit, true), (limit + 1, false)] {
        let mut webp = b"RIFF\0\0\0\0WEBP".to_vec();
        webp.resize(size, 0);
        let mut user = Message::user(ConversationId::new(), None, "describe");
        user.attachments.push(Attachment {
            id: AttachmentId::new(),
            name: "photo.jpg".to_owned(),
            mime_type: "image/jpeg".to_owned(),
            kind: AttachmentKind::Image,
            size_bytes: size as u64,
            path: None,
            data_base64: Some(STANDARD.encode(&webp)),
            blob_sha256: None,
        });
        let result = anthropic
            .stream_chat(
                ChatRequest::new("claude-sonnet-4-5", vec![user], ModelParams::default()),
                CancellationToken::new(),
            )
            .await;
        match result {
            Ok(mut stream) => {
                assert!(accepted, "{size} bytes must be rejected before sending");
                while stream.next().await.is_some() {}
            }
            Err(ProviderError::InvalidConfig(message)) => {
                assert!(!accepted, "{size} bytes must be accepted: {message}");
                assert!(message.contains("7.5 MB limit for Anthropic"), "{message}");
            }
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    let requests = captured.lock().await;
    assert_eq!(requests.len(), 1);
    let source = &requests[0]["messages"][0]["content"][0]["source"];
    assert_eq!(source["media_type"], "image/webp");
    let sent = STANDARD
        .decode(source["data"].as_str().expect("image data"))
        .expect("valid base64");
    assert!(sent.len() <= limit);
}

/// Every JSON pointer in `value` that carries an ephemeral `cache_control` marker.
fn cache_breakpoints(value: &Value) -> Vec<String> {
    fn walk(value: &Value, path: &str, found: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(marker) = map.get("cache_control") {
                    assert_eq!(marker, &json!({"type": "ephemeral"}));
                    found.push(path.to_owned());
                }
                for (key, child) in map {
                    walk(child, &format!("{path}/{key}"), found);
                }
            }
            Value::Array(items) => {
                for (idx, child) in items.iter().enumerate() {
                    walk(child, &format!("{path}/{idx}"), found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, "", &mut found);
    found.sort();
    found
}

/// Mock of Anthropic's prefix cache: remembers the prefix ending at each marked
/// block and reports the longest remembered prefix of a request as cache reads,
/// using bytes as tokens.
#[derive(Default)]
struct MockPromptCache {
    entries: std::collections::HashSet<String>,
}

impl MockPromptCache {
    /// Returns `(input, cache_creation, cache_read)` token counts for `body`.
    fn process(&mut self, body: &Value) -> (usize, usize, usize) {
        let mut blocks: Vec<Value> = Vec::new();
        for section in ["tools", "system"] {
            blocks.extend(body[section].as_array().cloned().unwrap_or_default());
        }
        for message in body["messages"].as_array().expect("messages") {
            for block in message["content"].as_array().expect("content blocks") {
                let mut block = block.clone();
                block["role"] = message["role"].clone();
                blocks.push(block);
            }
        }

        let mut prefix = String::new();
        let (mut read, mut cached_end) = (0, 0);
        let mut written = Vec::new();
        for mut block in blocks {
            let marker = block
                .as_object_mut()
                .expect("block object")
                .remove("cache_control");
            prefix.push_str(&block.to_string());
            if self.entries.contains(&prefix) {
                read = prefix.len();
            }
            if marker.is_some() {
                cached_end = prefix.len();
                written.push(prefix.clone());
            }
        }
        self.entries.extend(written);
        let cached_end = cached_end.max(read);
        (prefix.len() - cached_end, cached_end - read, read)
    }
}

fn anthropic_text_sse(text: &str, (input, creation, read): (usize, usize, usize)) -> Response {
    let events = [
        json!({"type": "message_start", "message": {"id": "msg", "usage": {
            "input_tokens": input,
            "cache_creation_input_tokens": creation,
            "cache_read_input_tokens": read,
            "output_tokens": 1
        }}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ];
    let sse: String = events
        .iter()
        .map(|e| {
            format!(
                "event: {}\ndata: {e}\n\n",
                e["type"].as_str().expect("type")
            )
        })
        .collect();
    sse_response(vec![Bytes::from(sse)])
}

async fn final_usage(
    provider: &dyn shale_providers::LlmProvider,
    req: ChatRequest,
) -> shale_core::provider::TokenUsage {
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream");
    let mut usage = None;
    while let Some(part) = stream.next().await {
        if let StreamPart::Usage(u) = part.expect("stream part") {
            usage = Some(u);
        }
    }
    usage.expect("usage reported")
}

fn cache_test_tools() -> Vec<McpToolSpec> {
    ["read", "write"]
        .into_iter()
        .map(|name| McpToolSpec {
            server_id: "fs".into(),
            name: name.into(),
            description: format!("{name} a file"),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            ..McpToolSpec::default()
        })
        .collect()
}

#[tokio::test]
async fn anthropic_cache_breakpoints_make_follow_up_requests_read_the_cache() {
    type Shared = Arc<Mutex<(MockPromptCache, Vec<Value>)>>;
    let shared: Shared = Arc::default();
    let shared_srv = Arc::clone(&shared);
    let app = Router::new().route(
        "/v1/messages",
        post(move |axum::Json(body): axum::Json<Value>| {
            let shared = Arc::clone(&shared_srv);
            async move {
                let mut guard = shared.lock().await;
                let counts = guard.0.process(&body);
                guard.1.push(body);
                anthropic_text_sse("ok", counts)
            }
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-cache-test")),
    )
    .expect("build anthropic");

    let conv_id = ConversationId::new();
    let params = ModelParams {
        system_prompt: Some("Be concise.".into()),
        ..ModelParams::default()
    };
    let assistant = |text: &str| {
        Message::assistant(
            conv_id,
            None,
            ProviderKind::Anthropic,
            "claude-opus-5-6",
            text,
            MessageStatus::Complete,
        )
    };
    let request = |history: &[Message]| {
        ChatRequest::new("claude-opus-5-6", history.to_vec(), params.clone())
            .with_tools(cache_test_tools())
    };

    let mut history = vec![Message::user(conv_id, None, "first question")];
    let first = final_usage(provider.as_ref(), request(&history)).await;
    assert_eq!(first.cached_tokens, 0);
    assert!(first.cache_creation_tokens > 0);

    // The next turn ends with a tool result, the shape sent inside a tool loop.
    let mut tool_round = assistant("Reading it.");
    let mut call = ToolCallRecord::pending("fs", "read", json!({"path": "a.rs"}));
    call.approval = ToolApprovalState::Approved;
    call.output = Some(ToolCallOutput {
        content: "fn main() {}".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    tool_round.tool_calls.push(call);
    history.extend([
        assistant("ok"),
        Message::user(conv_id, None, "second question"),
        tool_round,
    ]);
    let second = final_usage(provider.as_ref(), request(&history)).await;
    assert!(
        second.cached_tokens > 0,
        "second request must hit the cache"
    );
    // Everything the first request sent is read back, not only tools and system.
    assert_eq!(second.cached_tokens, first.input_tokens);

    let guard = shared.lock().await;
    let bodies = &guard.1;
    assert_eq!(
        cache_breakpoints(&bodies[0]),
        ["/messages/0/content/0", "/system/0", "/tools/1"]
    );
    // The message breakpoint rolls forward instead of accumulating markers.
    assert_eq!(
        cache_breakpoints(&bodies[1]),
        ["/messages/4/content/0", "/system/0", "/tools/1"]
    );
    assert_eq!(
        bodies[1]["messages"][4]["content"][0]["type"],
        "tool_result"
    );
}

#[tokio::test]
async fn anthropic_marks_only_prefixes_that_a_later_request_can_read() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let bodies_srv = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/messages",
        post(move |axum::Json(body): axum::Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                bodies.lock().await.push(body);
                anthropic_text_sse("ok", (10, 0, 0))
            }
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-cache-test")),
    )
    .expect("build anthropic");

    let own_prompt = "Be concise.";
    for reuse in [
        PromptReuse::Turn {
            cache_messages: false,
        },
        PromptReuse::Turn {
            cache_messages: true,
        },
        PromptReuse::OneOff,
    ] {
        let req = ChatRequest::new(
            "claude-opus-5-6",
            vec![sample_user_msg("hello")],
            ModelParams {
                system_prompt: Some(own_prompt.into()),
                ..ModelParams::default()
            },
        )
        .with_tools(cache_test_tools())
        .with_prompt_reuse(reuse);
        final_usage(provider.as_ref(), req).await;
    }

    let bodies = bodies.lock().await;
    assert_eq!(cache_breakpoints(&bodies[0]), ["/system/0", "/tools/1"]);
    assert_eq!(bodies[0]["system"][0]["text"], own_prompt);
    assert_eq!(bodies[0]["system"].as_array().unwrap().len(), 1);
    assert_eq!(
        cache_breakpoints(&bodies[1]),
        ["/messages/0/content/0", "/system/0", "/tools/1"]
    );
    assert!(cache_breakpoints(&bodies[2]).is_empty());
}

#[tokio::test]
async fn anthropic_retries_without_cache_control_when_server_rejects_it() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let bodies_srv = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/messages",
        post(move |axum::Json(body): axum::Json<Value>| {
            let bodies = Arc::clone(&bodies_srv);
            async move {
                let rejected = !cache_breakpoints(&body).is_empty();
                bodies.lock().await.push(body);
                if rejected {
                    let error = json!({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": "system.0.cache_control: Extra inputs are not permitted"
                    }});
                    return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
                }
                anthropic_text_sse("ok", (10, 0, 0))
            }
        }),
    );
    let base = spawn_mock(app).await;
    let provider = build_provider(
        &provider_cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-cache-test")),
    )
    .expect("build anthropic");

    let req = ChatRequest::new(
        "claude-opus-5-6",
        vec![sample_user_msg("hello")],
        ModelParams {
            system_prompt: Some("Be concise.".into()),
            ..ModelParams::default()
        },
    )
    .with_tools(cache_test_tools());
    final_usage(provider.as_ref(), req).await;

    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[1]["system"], "Be concise.");
}

#[tokio::test]
async fn anthropic_native_web_search_sends_server_tool_and_reports_citations() {
    let captured: Arc<Mutex<Option<Value>>> = Arc::default();
    let captured_srv = Arc::clone(&captured);
    let app = Router::new().route(
        "/v1/messages",
        post(move |body: String| {
            let captured = Arc::clone(&captured_srv);
            async move {
                *captured.lock().await = Some(serde_json::from_str(&body).expect("json"));
                let sse = concat!(
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"news\\\"}\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"web_search_tool_result\",\"tool_use_id\":\"srvtoolu_1\",\"content\":[]}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                    "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\",\"citations\":[]}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"type\":\"web_search_result_location\",\"url\":\"https://example.com/news\",\"title\":\"News\",\"cited_text\":\"Headline\"}}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"Today.\"}}\n\n",
                    "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"pause_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n",
                );
                sse_response(vec![Bytes::from_static(sse.as_bytes())])
            }
        }),
    );
    let base = spawn_mock(app).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("{base}/v1");
    let provider =
        shale_providers::AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-test-key")))
            .unwrap();
    use shale_providers::LlmProvider as _;
    assert!(
        !provider.supports_native_web_search("claude-opus-5-6"),
        "custom endpoints must not be assumed to run server tools"
    );

    let req = ChatRequest::new(
        "claude-opus-5-6",
        vec![Message::user(ConversationId::new(), None, "news?")],
        ModelParams::default(),
    )
    .with_native_web_search(true);
    let parts: Vec<StreamPart> = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;

    let body = captured.lock().await.take().unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["type"], "web_search_20250305");
    assert!(parts.iter().any(|p| matches!(
        p,
        StreamPart::WebCitation(page)
            if page.url == "https://example.com/news" && page.title == "News" && page.snippet == "Headline"
    )));
    assert!(
        !parts
            .iter()
            .any(|p| matches!(p, StreamPart::ToolCall { .. }))
    );
    assert!(
        !parts.contains(&StreamPart::WebResults),
        "the search found nothing"
    );
    assert_eq!(
        parts.last(),
        Some(&StreamPart::Finish(FinishReason::Other(
            shale_providers::PAUSED_TURN_REASON.into()
        )))
    );
}

#[test]
fn native_web_search_is_limited_to_the_official_api_and_supported_models() {
    use shale_providers::LlmProvider as _;
    let official = shale_providers::AnthropicProvider::new(
        &ProviderConfig::for_kind(ProviderKind::Anthropic),
        Some(SecretKey::new("sk-ant-test-key")),
    )
    .unwrap();
    assert!(official.supports_native_web_search("claude-opus-5-6"));
    assert!(official.supports_native_web_search("claude-haiku-4-5-20251001"));
    assert!(!official.supports_native_web_search("claude-3-haiku-20240307"));
}
