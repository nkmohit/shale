//! Wire-level regression tests for Issue #131: multi-round tool turns must
//! replay in exact chronological order across OpenAI, Anthropic, and Gemini
//! (including persisted `provider_state` such as thinking blocks and
//! `thoughtSignature`), while remaining 100% backward compatible with legacy
//! single-round SQLite rows.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::ids::ConversationId;
use shale_core::mcp::{ToolApprovalState, ToolCallOutput, ToolCallRecord};
use shale_core::provider::{ModelParams, ProviderConfig, ProviderKind, ReasoningEffort, SecretKey};
use shale_core::tree::{Message, MessageStatus};
use shale_providers::{
    AnthropicProvider, ChatRequest, GeminiProvider, LlmProvider, OpenAiProvider, StreamPart,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn make_completed_tool_call(
    provider_call_id: &str,
    server_id: &str,
    tool_name: &str,
    arguments: Value,
    output: &str,
    round: Option<(u32, usize, usize)>,
    provider_state: Option<Value>,
) -> ToolCallRecord {
    let mut tc = ToolCallRecord::pending(server_id, tool_name, arguments);
    tc.provider_call_id = Some(provider_call_id.to_owned());
    tc.approval = ToolApprovalState::Approved;
    tc.output = Some(ToolCallOutput {
        content: output.to_owned(),
        is_error: false,
        structured_content: None,
    });
    if let Some((idx, start, end)) = round {
        tc.round_index = Some(idx);
        tc.round_content_start = Some(start);
        tc.round_content_end = Some(end);
    }
    tc.provider_state = provider_state;
    tc
}

/// Builds a persisted multi-round assistant message matching the layout written
/// by `ChatEngine`:
/// - Round 0: `"Let me read Cargo.toml."` + `read_file`
/// - Round 1: `"Now let me grep."` + `grep`
/// - Final:   `"The answer is 42."`
fn build_multi_round_assistant_msg(
    conv: ConversationId,
    parent_id: shale_core::ids::MessageId,
    provider_kind: ProviderKind,
    model_id: &str,
    state_r0: Option<Value>,
    state_r1: Option<Value>,
) -> Message {
    let r0_text = "Let me read Cargo.toml.";
    let r1_text = "Now let me grep.";
    let final_text = "The answer is 42.";
    let full_content = format!("{r0_text}\n\n{r1_text}\n\n{final_text}");
    let r0_start = 0;
    let r0_end = r0_text.len();
    let r1_start = r0_end + 2;
    let r1_end = r1_start + r1_text.len();

    let mut msg = Message::assistant(
        conv,
        Some(parent_id),
        provider_kind,
        model_id,
        full_content,
        MessageStatus::Complete,
    );
    msg.tool_calls.push(make_completed_tool_call(
        "call_r0",
        "fs",
        "read_file",
        json!({ "path": "Cargo.toml" }),
        "name = \"shale\"",
        Some((0, r0_start, r0_end)),
        state_r0,
    ));
    msg.tool_calls.push(make_completed_tool_call(
        "call_r1",
        "fs",
        "grep",
        json!({ "pattern": "shale" }),
        "src/main.rs:1: shale",
        Some((1, r1_start, r1_end)),
        state_r1,
    ));
    msg
}

#[tokio::test]
async fn openai_replays_multi_round_tool_turn_in_chronological_order() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Follow-up reply.\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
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

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = format!("http://{addr}");
    let provider =
        OpenAiProvider::new(&cfg, Some(SecretKey::new("sk-test"))).expect("build provider");

    let conv = ConversationId::new();
    let u1 = Message::user(conv, None, "Read Cargo.toml then grep");
    let a1 =
        build_multi_round_assistant_msg(conv, u1.id, ProviderKind::OpenAi, "gpt-4o", None, None);
    let u2 = Message::user(conv, Some(a1.id), "Follow-up question");

    let mut stream = provider
        .stream_chat(
            ChatRequest::new("gpt-4o", vec![u1, a1, u2], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let msgs = reqs[0]["messages"].as_array().expect("messages array");
    assert_eq!(
        msgs.len(),
        7,
        "expected user -> a(r0) -> tool(r0) -> a(r1) -> tool(r1) -> a(final) -> user, got: {msgs:#?}"
    );

    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"], "Read Cargo.toml then grep");

    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"], "Let me read Cargo.toml.");
    assert_eq!(msgs[1]["tool_calls"].as_array().expect("r0 calls").len(), 1);
    assert_eq!(msgs[1]["tool_calls"][0]["id"], "call_r0");

    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["tool_call_id"], "call_r0");
    assert_eq!(msgs[2]["content"], "name = \"shale\"");

    assert_eq!(msgs[3]["role"], "assistant");
    assert_eq!(msgs[3]["content"], "Now let me grep.");
    assert_eq!(msgs[3]["tool_calls"].as_array().expect("r1 calls").len(), 1);
    assert_eq!(msgs[3]["tool_calls"][0]["id"], "call_r1");

    assert_eq!(msgs[4]["role"], "tool");
    assert_eq!(msgs[4]["tool_call_id"], "call_r1");
    assert_eq!(msgs[4]["content"], "src/main.rs:1: shale");

    assert_eq!(msgs[5]["role"], "assistant");
    assert_eq!(msgs[5]["content"], "The answer is 42.");
    assert!(msgs[5].get("tool_calls").is_none());

    assert_eq!(msgs[6]["role"], "user");
    assert_eq!(msgs[6]["content"], "Follow-up question");

    server.abort();
}

#[tokio::test]
async fn anthropic_replays_multi_round_tool_turn_and_persisted_thinking_blocks() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/messages",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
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
    let u1 = Message::user(conv, None, "Read Cargo.toml then grep");
    let thinking_r0 = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Round 0 thought", "signature": "sig_a0" }
        ]
    });
    let thinking_r1 = json!({
        "thinking_blocks": [
            { "type": "thinking", "thinking": "Round 1 thought", "signature": "sig_a1" }
        ]
    });
    let a1 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        Some(thinking_r0),
        Some(thinking_r1),
    );
    let u2 = Message::user(conv, Some(a1.id), "Follow-up question");

    // Note: req.replay_state is intentionally EMPTY to simulate a subsequent user turn.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "claude-sonnet-4-20250514",
                vec![u1, a1, u2],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let msgs = reqs[0]["messages"].as_array().expect("messages array");
    assert_eq!(
        msgs.len(),
        7,
        "expected strict alternating user/assistant rounds, got: {msgs:#?}"
    );

    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"][0]["text"], "Read Cargo.toml then grep");

    // Round 0 assistant: thinking -> text -> tool_use
    assert_eq!(msgs[1]["role"], "assistant");
    let r0_blocks = msgs[1]["content"].as_array().expect("r0 blocks");
    assert_eq!(r0_blocks.len(), 3);
    assert_eq!(r0_blocks[0]["type"], "thinking");
    assert_eq!(r0_blocks[0]["signature"], "sig_a0");
    assert_eq!(r0_blocks[1]["type"], "text");
    assert_eq!(r0_blocks[1]["text"], "Let me read Cargo.toml.");
    assert_eq!(r0_blocks[2]["type"], "tool_use");
    assert_eq!(r0_blocks[2]["id"], "call_r0");

    // Round 0 tool result
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[2]["content"][0]["tool_use_id"], "call_r0");

    // Round 1 assistant: thinking -> text -> tool_use
    assert_eq!(msgs[3]["role"], "assistant");
    let r1_blocks = msgs[3]["content"].as_array().expect("r1 blocks");
    assert_eq!(r1_blocks.len(), 3);
    assert_eq!(r1_blocks[0]["type"], "thinking");
    assert_eq!(r1_blocks[0]["signature"], "sig_a1");
    assert_eq!(r1_blocks[1]["type"], "text");
    assert_eq!(r1_blocks[1]["text"], "Now let me grep.");
    assert_eq!(r1_blocks[2]["type"], "tool_use");
    assert_eq!(r1_blocks[2]["id"], "call_r1");

    // Round 1 tool result
    assert_eq!(msgs[4]["role"], "user");
    assert_eq!(msgs[4]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[4]["content"][0]["tool_use_id"], "call_r1");

    // Final assistant answer
    assert_eq!(msgs[5]["role"], "assistant");
    let final_blocks = msgs[5]["content"].as_array().expect("final blocks");
    assert_eq!(final_blocks.len(), 1);
    assert_eq!(final_blocks[0]["type"], "text");
    assert_eq!(final_blocks[0]["text"], "The answer is 42.");

    // Next user turn
    assert_eq!(msgs[6]["role"], "user");
    assert_eq!(msgs[6]["content"][0]["text"], "Follow-up question");

    server.abort();
}

#[tokio::test]
async fn gemini3_replays_multi_round_tool_turn_with_persisted_thought_signatures() {
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/models/{model_action}",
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
    let a1 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Google,
        "gemini-3-pro-preview",
        Some(json!({ "thoughtSignature": "sig_gem_r0" })),
        Some(json!({ "thoughtSignature": "sig_gem_r1" })),
    );
    let u2 = Message::user(conv, Some(a1.id), "Follow-up question");

    // Empty req.replay_state: signatures must come from persisted ToolCallRecord.provider_state.
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(
                "gemini-3-pro-preview",
                vec![u1, a1, u2],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    assert_eq!(reqs.len(), 1);
    let contents = reqs[0]["contents"].as_array().expect("contents array");
    assert_eq!(
        contents.len(),
        7,
        "expected user -> model(r0) -> user(fr0) -> model(r1) -> user(fr1) -> model(final) -> user, got: {contents:#?}"
    );

    assert_eq!(contents[0]["role"], "user");
    assert_eq!(contents[0]["parts"][0]["text"], "Read Cargo.toml then grep");

    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][0]["text"], "Let me read Cargo.toml.");
    assert_eq!(
        contents[1]["parts"][1]["functionCall"]["name"],
        "fs__read_file"
    );
    assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "sig_gem_r0");

    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["name"],
        "fs__read_file"
    );

    assert_eq!(contents[3]["role"], "model");
    assert_eq!(contents[3]["parts"][0]["text"], "Now let me grep.");
    assert_eq!(contents[3]["parts"][1]["functionCall"]["name"], "fs__grep");
    assert_eq!(contents[3]["parts"][1]["thoughtSignature"], "sig_gem_r1");

    assert_eq!(contents[4]["role"], "user");
    assert_eq!(
        contents[4]["parts"][0]["functionResponse"]["name"],
        "fs__grep"
    );

    assert_eq!(contents[5]["role"], "model");
    assert_eq!(
        contents[5]["parts"].as_array().expect("final parts").len(),
        1
    );
    assert_eq!(contents[5]["parts"][0]["text"], "The answer is 42.");

    assert_eq!(contents[6]["role"], "user");
    assert_eq!(contents[6]["parts"][0]["text"], "Follow-up question");

    server.abort();
}

#[tokio::test]
async fn legacy_single_round_json_deserializes_and_replays_backcompat() {
    // Legacy SQLite tool_calls_json row without provider_state / round_* fields.
    let legacy_json = json!([{
        "id": shale_core::ids::ToolCallId::new(),
        "provider_call_id": "call_legacy_1",
        "server_id": "fs",
        "tool_name": "read_file",
        "arguments": { "path": "README.md" },
        "approval": ToolApprovalState::Approved,
        "output": { "content": "hello", "is_error": false },
        "started_at": "2025-01-01T00:00:00Z",
        "finished_at": "2025-01-01T00:00:01Z"
    }]);
    let records: Vec<ToolCallRecord> =
        serde_json::from_value(legacy_json).expect("legacy ToolCallRecord JSON must deserialize");
    assert_eq!(records.len(), 1);
    assert!(records[0].provider_state.is_none());
    assert!(records[0].round_index.is_none());
    assert!(records[0].round_content_start.is_none());
    assert!(records[0].round_content_end.is_none());

    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/chat/completions",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body);
                    let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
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

    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = format!("http://{addr}");
    let provider =
        OpenAiProvider::new(&cfg, Some(SecretKey::new("sk-test"))).expect("build provider");

    let conv = ConversationId::new();
    let u1 = Message::user(conv, None, "Read README");
    let mut a1 = Message::assistant(
        conv,
        Some(u1.id),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Legacy assistant text",
        MessageStatus::Complete,
    );
    a1.tool_calls = records;
    let u2 = Message::user(conv, Some(a1.id), "Next question");

    let mut stream = provider
        .stream_chat(
            ChatRequest::new("gpt-4o", vec![u1, a1, u2], ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    while let Some(part) = stream.next().await {
        part.expect("part");
    }

    let reqs = captured.lock().await;
    let msgs = reqs[0]["messages"].as_array().expect("messages array");
    // Legacy single-round replay: user -> assistant(text + call) -> tool -> user
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"], "Legacy assistant text");
    assert_eq!(msgs[1]["tool_calls"][0]["id"], "call_legacy_1");
    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["tool_call_id"], "call_legacy_1");
    assert_eq!(msgs[3]["role"], "user");
    assert_eq!(msgs[3]["content"], "Next question");

    server.abort();
}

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
            "/messages",
            post(
                |State(cap): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
                    cap.lock().await.push(body.clone());

                    // Simulate Anthropic's prefix check: reject any request whose
                    // system prompt changed since turn 1 ("RAG citations") and that
                    // still contains prior-turn thinking/redacted_thinking blocks
                    // (before the latest user text turn).
                    let system_changed = body
                        .get("system")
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
    let a1 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "claude-opus-5-5",
        Some(thinking_r0),
        Some(thinking_r1),
    );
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
            "/messages",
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
    let a1_claude4 = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "claude-sonnet-4-20250514",
        Some(thinking_r0.clone()),
        Some(thinking_r1.clone()),
    );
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
    let a1_foreign_provider = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::OpenAi,
        "claude-sonnet-4-20250514",
        Some(thinking_r0),
        Some(thinking_r1),
    );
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
            "/models/{model_action}",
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
    let a1_pro = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Google,
        "gemini-3-pro-preview",
        Some(json!({ "thoughtSignature": "sig_pro_r0" })),
        Some(json!({ "thoughtSignature": "sig_pro_r1" })),
    );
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
    let a1_anthropic = build_multi_round_assistant_msg(
        conv,
        u1.id,
        ProviderKind::Anthropic,
        "gemini-3-pro-preview",
        Some(json!({ "thoughtSignature": "sig_foreign_provider" })),
        None,
    );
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
