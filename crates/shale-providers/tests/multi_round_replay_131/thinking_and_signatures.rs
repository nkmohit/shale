use super::*;

/// Regression test for Anthropic preserved-thinking prefix checks (e.g.
/// `claude-opus-5-5` when RAG citations, MCP tools, or presets change between
/// turns): when Anthropic returns HTTP 400 complaining that a replayed
/// `thinking` block signature is bound to a different conversation/prefix,
/// `AnthropicProvider` must strip prior-turn thinking blocks, preserve active
/// top-level `thinking` config and in-progress tool-loop thinking blocks, and
/// retry cleanly to a 200 response.
#[tokio::test]
async fn anthropic_prefix_mismatch_400_retries_with_prior_thinking_stripped() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body.clone());

                    // Simulate Anthropic's prefix check: reject any request whose
                    // system prompt changed since turn 1 ("RAG citations") and that
                    // still contains prior-turn thinking/redacted_thinking blocks
                    // (before the latest user text turn).
                    let system_changed = body
                        .pointer("/system/0/text")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.contains("RAG citations"));
                    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
                    let last_user_text_idx = msgs.iter().rposition(|m| {
                        m["role"] == "user"
                            && m["content"]
                                .as_array()
                                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "text"))
                    });
                    let has_prior_turn_thinking = msgs.iter().enumerate().any(|(idx, m)| {
                        last_user_text_idx.is_some_and(|u| idx < u)
                            && m["role"] == "assistant"
                            && m["content"].as_array().is_some_and(|blocks| {
                                blocks.iter().any(|b| {
                                    matches!(
                                        b.get("type").and_then(Value::as_str),
                                        Some("thinking" | "redacted_thinking")
                                    )
                                })
                            })
                    });

                    if system_changed && has_prior_turn_thinking {
                        return (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "type": "error",
                                "error": {
                                    "type": "invalid_request_error",
                                    "message": "Invalid `signature` in `thinking` block. The block is bound to a different conversation"
                                }
                            })),
                        )
                            .into_response();
                    }

                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ok\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Recovered after strip\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        sse,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&captured));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("http://{addr}");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-test"))).expect("build provider");

    let conv = ConversationId::new();
    let u1 = Message::user(conv, None, "Read Cargo.toml then grep");
    let thinking_r0 = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Round 0 thought", "signature": "sig_a0" }
        ]
    });
    let thinking_r1 = json!({
        "thinking_blocks": [
            { "type": "redacted_thinking", "data": "opaque_redacted_blob" }
        ]
    });
    let mut a1 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "claude-opus-5-5",
        Some(thinking_r0),
        Some(thinking_r1),
    );
    a1.reasoning_origin = provider.reasoning_origin();
    let u2 = Message::user(conv, Some(a1.id), "Follow-up with RAG context");

    // Case 1: Subsequent turn with changed system prompt (e.g. RAG citations)
    // and extended thinking enabled on the active turn.
    let params = ModelParams {
        system_prompt: Some("You are helpful.\n\nRAG citations: [doc-1]".to_owned()),
        reasoning_effort: Some(ReasoningEffort::Medium),
        ..ModelParams::default()
    };

    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "claude-opus-5-5",
                vec![u1.clone(), a1.clone(), u2.clone()],
                params.clone(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("should recover cleanly from prefix-mismatch 400");
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::Text(t) = part.expect("part") {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "Recovered after strip");

    // Case 2: Active intra-turn tool loop on turn 2 (`[u1, a1, u2, a2_r0]`):
    // prior-turn thinking blocks in `a1` are stripped on 400 while `a2_r0`'s
    // live intra-turn thinking block is preserved.
    let mut a2_r0 = Message::assistant(
        conv,
        Some(u2.id),
        ProviderKind::Anthropic,
        "claude-opus-5-5",
        "Checking another file.",
        MessageStatus::Complete,
    );
    a2_r0.reasoning_origin = provider.reasoning_origin();
    let live_thinking = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Active turn thought", "signature": "sig_live_t2" }
        ]
    });
    a2_r0.tool_calls.push(make_completed_tool_call(
        "call_t2_r0",
        "fs",
        "read_file",
        json!({ "path": "src/lib.rs" }),
        "pub fn main() {}",
        None,
        Some(live_thinking.clone()),
    ));
    let mut replay_state = HashMap::new();
    replay_state.insert("call_t2_r0".to_owned(), live_thinking);

    let mut stream2 = provider
        .stream_chat(
            ChatRequest::new("claude-opus-5-5", vec![u1, a1, u2, a2_r0], params)
                .with_replay_state(replay_state),
            CancellationToken::new(),
        )
        .await
        .expect("active tool loop should also recover cleanly");
    while let Some(part) = stream2.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(
        reqs.len(),
        4,
        "2 attempts for Case 1 + 2 attempts for Case 2"
    );

    // Case 1 attempt 1 had prior-turn thinking blocks; attempt 2 stripped them
    // while keeping top-level `thinking` enabled and preserving chronological rounds.
    let c1_attempt1_r0 = reqs[0]["messages"][1]["content"].as_array().unwrap();
    assert_eq!(c1_attempt1_r0[0]["type"], "thinking");
    let c1_attempt2 = &reqs[1];
    assert!(
        c1_attempt2.get("thinking").is_some(),
        "top-level thinking config must remain enabled after stripping stale prior-turn blocks"
    );
    let c1_attempt2_msgs = c1_attempt2["messages"].as_array().unwrap();
    assert_eq!(c1_attempt2_msgs.len(), 7);
    let c1_a2_r0 = c1_attempt2_msgs[1]["content"].as_array().unwrap();
    assert_eq!(c1_a2_r0.len(), 2);
    assert_eq!(c1_a2_r0[0]["type"], "text");
    assert_eq!(c1_a2_r0[1]["type"], "tool_use");
    let c1_a2_r1 = c1_attempt2_msgs[3]["content"].as_array().unwrap();
    assert_eq!(c1_a2_r1.len(), 2);
    assert_eq!(c1_a2_r1[0]["type"], "text");
    assert_eq!(c1_a2_r1[1]["type"], "tool_use");

    // Case 2 attempt 2 stripped `a1` thinking blocks but kept `a2_r0`'s live thinking block!
    let c2_attempt2_msgs = reqs[3]["messages"].as_array().unwrap();
    let c2_prior_r0 = c2_attempt2_msgs[1]["content"].as_array().unwrap();
    assert!(
        !c2_prior_r0
            .iter()
            .any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking"))),
        "prior-turn thinking blocks must be stripped"
    );
    let c2_live_asst = c2_attempt2_msgs[7]["content"].as_array().unwrap();
    assert_eq!(
        c2_live_asst[0]["type"], "thinking",
        "in-progress tool-loop thinking block must be preserved"
    );
    assert_eq!(c2_live_asst[0]["signature"], "sig_live_t2");

    server.abort();
}

/// Regression test: switching models (e.g. Claude 4.x -> Claude 3.5 or another
/// Claude model) or switching providers (e.g. Google/OpenAI -> Anthropic) must
/// never replay foreign `thinking_blocks` from `provider_state`.
#[tokio::test]
async fn anthropic_model_and_provider_switch_skips_foreign_thinking_blocks() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/messages",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_sw\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Ok\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    );
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        sse,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&captured));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = format!("http://{addr}");
    let provider =
        AnthropicProvider::new(&cfg, Some(SecretKey::new("sk-ant-test"))).expect("build provider");

    let conv = ConversationId::new();
    let thinking_r0 = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Round 0 thought", "signature": "sig_foreign_0" }
        ]
    });
    let thinking_r1 = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Round 1 thought", "signature": "sig_foreign_1" }
        ]
    });

    // Case A: Model switch Claude 4.x -> Claude 3.5 (non-thinking model).
    let u1 = Message::user(conv, None, "Read Cargo.toml then grep");
    let mut a1_claude4 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        Some(thinking_r0.clone()),
        Some(thinking_r1.clone()),
    );
    a1_claude4.reasoning_origin = provider.reasoning_origin();
    let u2 = Message::user(conv, Some(a1_claude4.id), "Continue on Claude 3.5");
    let mut s1 = provider
        .stream_chat(
            ChatRequest::new(
                "claude-3-5-sonnet-20241022",
                vec![u1.clone(), a1_claude4.clone(), u2.clone()],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream claude 3.5");
    while let Some(part) = s1.next().await {
        part.expect("part");
    }

    // Case B: Model switch Claude Sonnet 4 -> Claude Opus 4 (different thinking model).
    let mut s2 = provider
        .stream_chat(
            ChatRequest::new(
                "claude-opus-4-20250514",
                vec![u1.clone(), a1_claude4, u2.clone()],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream claude opus 4");
    while let Some(part) = s2.next().await {
        part.expect("part");
    }

    // Case C: Provider switch (message produced by non-Anthropic provider).
    let mut a1_foreign_provider = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::OpenAi,
        "claude-sonnet-4-20250514",
        Some(thinking_r0),
        Some(thinking_r1),
    );
    a1_foreign_provider.reasoning_origin = provider.reasoning_origin();
    let mut s3 = provider
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![u1, a1_foreign_provider, u2],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream foreign provider");
    while let Some(part) = s3.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 3);
    for (idx, body) in reqs.iter().enumerate() {
        let msgs = body["messages"].as_array().expect("messages");
        assert_eq!(
            msgs.len(),
            7,
            "case {idx} must preserve chronological rounds"
        );
        for msg in msgs {
            let blocks = msg["content"].as_array().expect("blocks");
            assert!(
                !blocks.iter().any(|b| {
                    matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                }),
                "case {idx} must not replay foreign thinking_blocks: {blocks:#?}"
            );
        }
    }

    server.abort();
}

/// Regression test: Gemini must not replay persisted `thoughtSignature` across
/// model switches (e.g. `gemini-3-pro-preview` -> `gemini-3-flash-preview`) or
/// provider switches.
#[tokio::test]
async fn gemini_model_and_provider_switch_skips_foreign_thought_signatures() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1beta/models/{model_action}",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                    (
                        StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        sse,
                    )
                        .into_response()
                },
            ),
        )
        .with_state(Arc::clone(&captured));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Google);
    cfg.base_url = format!("http://{addr}");
    let provider =
        GeminiProvider::new(&cfg, Some(SecretKey::new("gem-test"))).expect("build provider");

    let conv = ConversationId::new();
    let u1 = Message::user(conv, None, "Read Cargo.toml then grep");
    let mut a1_pro = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Google,
        "gemini-3-pro-preview",
        Some(json!({ "thoughtSignature": "sig_pro_r0" })),
        Some(json!({ "thoughtSignature": "sig_pro_r1" })),
    );
    a1_pro.reasoning_origin = provider.reasoning_origin();
    let u2 = Message::user(conv, Some(a1_pro.id), "Continue on Flash");

    // Case A: Model switch gemini-3-pro-preview -> gemini-3-flash-preview.
    let mut s1 = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-3-flash-preview",
                vec![u1.clone(), a1_pro, u2.clone()],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream flash");
    while let Some(part) = s1.next().await {
        part.expect("part");
    }

    // Case B: Provider switch (Anthropic message replayed to Gemini 3 Pro).
    let mut a1_anthropic = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "gemini-3-pro-preview",
        Some(json!({ "thoughtSignature": "sig_foreign_provider" })),
        None,
    );
    a1_anthropic.reasoning_origin = provider.reasoning_origin();
    let mut s2 = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-3-pro-preview",
                vec![u1, a1_anthropic, u2],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream foreign provider");
    while let Some(part) = s2.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 2);
    for (idx, body) in reqs.iter().enumerate() {
        let serialized = body.to_string();
        assert!(
            !serialized.contains("thoughtSignature"),
            "case {idx} must not leak foreign thoughtSignature: {serialized}"
        );
    }

    server.abort();
}
