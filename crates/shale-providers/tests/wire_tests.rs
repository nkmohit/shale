//! End-to-end wire and mock-server tests for `shale-providers`.
//!
//! Every test runs against a local `axum` server bound to `127.0.0.1:0` with
//! zero external network access.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode, Uri};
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
    ChatRequest, CoalesceConfig, CoalescedEvent, DEFAULT_COALESCE_WINDOW, FinishReason,
    ProviderError, StreamPart, build_provider, coalesce_stream, detect_local_servers_at,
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

fn sample_user_msg(text: &str) -> Message {
    Message::user(ConversationId::new(), None, text)
}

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
        },
        McpToolSpec {
            server_id: "fs".into(),
            name: "list_dir".into(),
            description: "List directory".into(),
            input_schema: json!({"type": "object", "properties": {"dir": {"type": "string"}}}),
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
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                ..
            } => calls.push((provider_call_id, name, arguments)),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
            StreamPart::Reasoning(_) => {}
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
    assert!(sent.get("temperature").is_none());
    assert!(sent.get("top_p").is_none());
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
        assert_eq!(bodies[0]["system"], "Be concise.");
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
    let mut rec = ToolCallRecord::pending("fs", "read", json!({"path": "a.rs"}));
    rec.provider_call_id = Some(cid.clone());
    rec.approval = ToolApprovalState::Approved;
    rec.output = Some(ToolCallOutput {
        content: "fn main() {}".into(),
        is_error: false,
        structured_content: None,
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
        matches!(err, ProviderError::Http { status: 529, .. }),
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
            StreamPart::ToolCall {
                provider_call_id,
                name,
                arguments,
                provider_state,
            } => call = Some((provider_call_id, name, arguments, provider_state)),
            StreamPart::Usage(u) => usage = Some(u),
            StreamPart::Finish(f) => finish = Some(f),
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
    assert!(gpt4o.supports_vision);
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
    let mut tc = ToolCallRecord::pending("wx", "get_weather", json!({"city": "Paris"}));
    tc.provider_call_id = Some("call_g1".into());
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: "22C sunny".into(),
        is_error: false,
        structured_content: None,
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
        "22C sunny"
    );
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
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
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
