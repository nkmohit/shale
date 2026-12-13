//! Regression tests for Issues #39 and #50 covering tool-call streaming
//! truncation, globally unique synthetic call IDs, Anthropic interleaved
//! thinking & `content_block.input`, Anthropic/Gemini/OpenAI-compat wire
//! compatibility, schema sanitization, and model-discovery pagination.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::mcp::{McpToolSpec, ToolApprovalState, ToolCallOutput, ToolCallRecord};
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use shale_core::tree::{Message, MessageStatus};
use shale_providers::{
    ChatRequest, FinishReason, ProviderError, StreamPart, build_provider, sanitize_openapi_schema,
};
use tokio::sync::Mutex;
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

fn sse_response(chunks: Vec<Bytes>) -> Response {
    let stream = futures::stream::iter(chunks.into_iter().map(Ok::<Bytes, std::io::Error>));
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn provider_cfg(kind: ProviderKind, base_url: String) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg
}

fn user_msg(conv_id: ConversationId, text: &str) -> Message {
    Message::user(conv_id, None, text)
}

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
            "/anthropic/messages",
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
    let mut rec1 = ToolCallRecord::pending("fs", "read", json!({"path": "a.rs"}));
    rec1.provider_call_id = Some(cid1.clone());
    rec1.approval = ToolApprovalState::Approved;
    rec1.output = Some(ToolCallOutput {
        content: "contents of a".into(),
        is_error: false,
        structured_content: None,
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
    let mut rec2 = ToolCallRecord::pending("fs", "read", json!({"path": "b.rs"}));
    rec2.provider_call_id = Some(cid2.clone());
    rec2.approval = ToolApprovalState::Approved;
    rec2.output = Some(ToolCallOutput {
        content: "contents of b".into(),
        is_error: false,
        structured_content: None,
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
    assert_eq!(t_models.len(), 3);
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
    assert!(!m_large.supports_vision);
    let pixtral = m_models
        .iter()
        .find(|m| m.id == "pixtral-large-latest")
        .expect("pixtral");
    assert!(pixtral.supports_vision);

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
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::ToolCall { .. } => {}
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
            "/anthropic/models",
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
            "/gemini/models",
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
