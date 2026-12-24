//! Issue #444: reasoning streamed by OpenAI-compatible servers must be sent back
//! on the assistant message of the tool round that produced it.

use super::*;

/// Mock server that records request bodies and answers with one SSE body per request.
async fn spawn_scripted(rounds: Vec<Vec<Value>>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let recorded = Arc::clone(&bodies);
    let rounds = Arc::new(rounds);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let recorded = Arc::clone(&recorded);
            let rounds = Arc::clone(&rounds);
            async move {
                let mut recorded = recorded.lock().await;
                let mut sse = String::new();
                for chunk in &rounds[recorded.len()] {
                    sse.push_str(&format!("data: {chunk}\n\n"));
                }
                sse.push_str("data: [DONE]\n\n");
                recorded.push(serde_json::from_str(&body).expect("json body"));
                sse_response(vec![Bytes::from(sse)])
            }
        }),
    );
    (format!("{}/v1", spawn_mock(app).await), bodies)
}

fn delta(delta: Value) -> Value {
    json!({ "choices": [{ "index": 0, "delta": delta }] })
}

fn finish(reason: &str) -> Value {
    json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] })
}

fn tool_call(index: usize, id: &str) -> Value {
    delta(json!({ "tool_calls": [{
        "index": index,
        "id": id,
        "type": "function",
        "function": { "name": "fs__read", "arguments": "{}" },
    }] }))
}

/// Streams one round and returns its reasoning text and the assistant message
/// that the engine would append to the history, with every tool call completed.
async fn run_round(
    base: &str,
    kind: ProviderKind,
    model: &str,
    history: &[Message],
) -> (String, Message) {
    // Every round must come from the same provider card, as in the app.
    let mut config = provider_cfg(kind, base.to_owned());
    config.id = ProviderConfig::default_configs()[0].id;
    let provider =
        build_provider(&config, Some(SecretKey::new("sk-replay-test"))).expect("build provider");
    let mut stream = provider
        .stream_chat(
            ChatRequest::new(model, history.to_vec(), ModelParams::default()),
            CancellationToken::new(),
        )
        .await
        .expect("stream");
    let mut assistant = Message::assistant(
        history[0].conversation_id,
        history.last().map(|m| m.id),
        kind,
        model,
        "",
        MessageStatus::Complete,
    );
    assistant.reasoning_origin = provider.reasoning_origin();
    let mut reasoning = String::new();
    while let Some(part) = stream.next().await {
        match part.expect("part") {
            StreamPart::Text(text) => assistant.content.push_str(&text),
            StreamPart::Reasoning(text) => reasoning.push_str(&text),
            StreamPart::ToolCall {
                provider_call_id,
                arguments,
                provider_state,
                ..
            } => {
                let mut record = ToolCallRecord::pending("fs", "read", arguments);
                record.provider_call_id = Some(provider_call_id);
                record.provider_state = provider_state;
                record.approval = ToolApprovalState::Approved;
                record.output = Some(ToolCallOutput {
                    content: "ok".into(),
                    is_error: false,
                    structured_content: None,
                    parts: Vec::new(),
                });
                assistant.tool_calls.push(record);
            }
            StreamPart::TextWasReasoning => {
                reasoning.push_str(&std::mem::take(&mut assistant.content));
            }
            StreamPart::Usage(_)
            | StreamPart::Progress
            | StreamPart::Finish(_)
            | StreamPart::Refusal(_)
            | StreamPart::Image(_)
            | StreamPart::WebResults
            | StreamPart::WebCitation(_)
            | StreamPart::ReplayState { .. } => {}
        }
    }
    (reasoning, assistant)
}

fn assistant_messages(body: &Value) -> Vec<Value> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|m| m["role"] == "assistant")
        .cloned()
        .collect()
}

#[tokio::test]
async fn openrouter_reasoning_details_round_trip_across_tool_rounds() {
    let text = |text: &str, signature: Value| {
        delta(json!({
            "reasoning": text,
            "reasoning_details": [{
                "type": "reasoning.text",
                "text": text,
                "signature": signature,
                "format": "anthropic-claude-v1",
                "index": 0,
            }],
        }))
    };
    let encrypted = |id: &str, data: &str| {
        json!({
            "type": "reasoning.encrypted",
            "data": data,
            "id": id,
            "format": "google-gemini-v1",
            "index": 0,
        })
    };
    let (base, bodies) = spawn_scripted(vec![
        // One signed block split into fragments, then two parallel calls.
        vec![
            text("Look ", Value::Null),
            text("first.", Value::Null),
            delta(json!({ "reasoning_details": [{
                "type": "reasoning.text", "signature": "sig_1", "index": 0,
            }] })),
            tool_call(0, "call_a"),
            tool_call(1, "call_b"),
            finish("tool_calls"),
        ],
        // Opaque blocks that arrive after the tool calls and share an index.
        vec![
            tool_call(0, "call_c"),
            delta(json!({ "reasoning_details": [encrypted("call_c", "blob_1")] })),
            delta(json!({ "reasoning_details": [encrypted("call_d", "blob_2")] })),
            finish("tool_calls"),
        ],
        vec![delta(json!({ "content": "Done." })), finish("stop")],
        vec![delta(json!({ "content": "Other." })), finish("stop")],
    ])
    .await;

    let kind = ProviderKind::OpenRouter;
    let model = "anthropic/claude-sonnet-4";
    let mut history = vec![sample_user_msg("read twice")];
    for round in 0..3 {
        let (reasoning, assistant) = run_round(&base, kind, model, &history).await;
        if round == 0 {
            assert_eq!(reasoning, "Look first.");
            assert_eq!(assistant.tool_calls.len(), 2);
            assert!(assistant.tool_calls[1].provider_state.is_none());
        }
        // Go through JSON, as the persisted tool calls do. The origin is not part
        // of the JSON, because the database keeps it in its own column.
        let stored = serde_json::to_string(&assistant).expect("serialize");
        let mut loaded: Message = serde_json::from_str(&stored).expect("deserialize");
        assert_eq!(loaded.reasoning_origin, None);
        loaded.reasoning_origin = assistant.reasoning_origin;
        history.push(loaded);
    }
    // Another model must not receive this model's signed blocks.
    run_round(&base, kind, "google/gemini-3-pro-preview", &history).await;

    let bodies = bodies.lock().await;
    let sent = assistant_messages(&bodies[2]);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["reasoning"], "Look first.");
    assert_eq!(
        sent[0]["reasoning_details"],
        json!([{
            "type": "reasoning.text",
            "text": "Look first.",
            "signature": "sig_1",
            "format": "anthropic-claude-v1",
            "index": 0,
        }])
    );
    assert!(sent[1].get("reasoning").is_none());
    assert_eq!(
        sent[1]["reasoning_details"],
        json!([encrypted("call_c", "blob_1"), encrypted("call_d", "blob_2")])
    );
    // Round 1 is replayed the same way in the request that follows it directly.
    assert_eq!(assistant_messages(&bodies[1])[0], sent[0]);
    for message in assistant_messages(&bodies[3]) {
        assert!(message.get("reasoning").is_none());
        assert!(message.get("reasoning_details").is_none());
    }
}

#[tokio::test]
async fn compatible_server_reasoning_content_round_trips_across_tool_rounds() {
    let (base, bodies) = spawn_scripted(vec![
        vec![
            delta(json!({ "role": "assistant", "content": null, "reasoning_content": "" })),
            delta(json!({ "reasoning_content": "Need " })),
            delta(json!({ "reasoning_content": "a file." })),
            delta(json!({ "content": "Reading." })),
            tool_call(0, "call_a"),
            finish("tool_calls"),
        ],
        // The field is present but empty: it must still be sent back.
        vec![
            delta(json!({ "reasoning_content": "" })),
            tool_call(0, "call_b"),
            finish("tool_calls"),
        ],
        vec![delta(json!({ "content": "Done." })), finish("stop")],
    ])
    .await;

    let mut history = vec![sample_user_msg("read twice")];
    for _ in 0..3 {
        let (_, assistant) = run_round(
            &base,
            ProviderKind::OpenAiCompatible,
            "deepseek-reasoner",
            &history,
        )
        .await;
        history.push(assistant);
    }

    let bodies = bodies.lock().await;
    let sent = assistant_messages(&bodies[2]);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["reasoning_content"], "Need a file.");
    assert_eq!(sent[0]["content"], "Reading.");
    assert_eq!(sent[1]["reasoning_content"], "");
    assert!(sent.iter().all(|m| m.get("reasoning_details").is_none()));
}

#[tokio::test]
async fn replayed_reasoning_is_dropped_when_the_server_rejects_the_field() {
    let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
    let recorded = Arc::clone(&bodies);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |body: String| {
            let recorded = Arc::clone(&recorded);
            async move {
                let body: Value = serde_json::from_str(&body).expect("json body");
                let rejected = assistant_messages(&body)
                    .iter()
                    .any(|m| m.get("reasoning").is_some());
                recorded.lock().await.push(body);
                if rejected {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"message":"'messages.1': property 'reasoning' is unsupported"}}"#,
                    )
                        .into_response();
                }
                let sse = format!(
                    "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    delta(json!({ "reasoning": "Think." })),
                    tool_call(0, "call_a"),
                    finish("tool_calls"),
                );
                sse_response(vec![Bytes::from(sse)])
            }
        }),
    );
    let base = format!("{}/v1", spawn_mock(app).await);
    let kind = ProviderKind::OpenAiCompatible;

    let mut history = vec![sample_user_msg("read")];
    let (_, assistant) = run_round(&base, kind, "strict-model", &history).await;
    history.push(assistant);
    run_round(&base, kind, "strict-model", &history).await;

    let bodies = bodies.lock().await;
    assert_eq!(bodies.len(), 3, "one rejected request and one retry");
    assert_eq!(assistant_messages(&bodies[1])[0]["reasoning"], "Think.");
    let retried = &assistant_messages(&bodies[2])[0];
    assert!(retried.get("reasoning").is_none());
    assert_eq!(retried["tool_calls"][0]["id"], "call_a");
}

/// DeepSeek's documented 400 must reach the user as advice, not as the raw text.
#[tokio::test]
async fn history_without_usable_reasoning_is_explained_in_plain_words() {
    let requests = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&requests);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let counter = Arc::clone(&counter);
            async move {
                *counter.lock().await += 1;
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API.","type":"invalid_request_error"}}"#,
                )
                    .into_response()
            }
        }),
    );
    let base = format!("{}/v1", spawn_mock(app).await);
    let kind = ProviderKind::OpenAiCompatible;
    let provider = build_provider(
        &provider_cfg(kind, base),
        Some(SecretKey::new("sk-replay-test")),
    )
    .expect("build provider");
    let user = sample_user_msg("hi");
    let earlier = Message::assistant(
        user.conversation_id,
        Some(user.id),
        ProviderKind::Anthropic,
        "claude-sonnet-4",
        "Hello.",
        MessageStatus::Complete,
    );
    let Err(err) = provider
        .stream_chat(
            ChatRequest::new(
                "deepseek-v4-pro",
                vec![user, earlier, sample_user_msg("again")],
                ModelParams::default(),
            ),
            CancellationToken::new(),
        )
        .await
    else {
        panic!("the server rejected the request");
    };
    let text = err.to_string();
    for part in [
        "turn off MCP tools",
        "compact the branch",
        "start a new chat",
    ] {
        assert!(text.contains(part), "{text}");
    }
    assert!(!text.contains("reasoning_content"), "{text}");
    assert_eq!(*requests.lock().await, 1, "a retry cannot fix this");
}
