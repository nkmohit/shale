//! Ollama's native API and the context lookups of Ollama and LM Studio.

use super::*;

use axum::extract::State;
use shale_core::ids::AttachmentId;
use shale_core::local_runtime::{KeepLoaded, LoadedModel, ServedContext};
use shale_core::tree::{Attachment, AttachmentKind};

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// Serves `answer(path, body)` for every request and records what was asked.
async fn spawn_recorder(answer: fn(&str, &Value) -> Response) -> (String, Calls) {
    let calls: Calls = Arc::default();
    let app = Router::new()
        .fallback(
            move |State(calls): State<Calls>, uri: Uri, body: String| async move {
                let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                let response = answer(uri.path(), &body);
                calls.lock().await.push((uri.path().to_owned(), body));
                response
            },
        )
        .with_state(Arc::clone(&calls));
    (spawn_mock(app).await, calls)
}

fn json_answer(value: &Value) -> Response {
    value.to_string().into_response()
}

fn done_answer() -> Response {
    json_answer(&json!({ "message": { "content": "ok" }, "done": true, "done_reason": "stop" }))
}

async fn collect(base: String, req: ChatRequest) -> Vec<StreamPart> {
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    provider
        .stream_chat(req, CancellationToken::new())
        .await
        .expect("stream")
        .map(|part| part.expect("part"))
        .collect()
        .await
}

#[tokio::test]
async fn ollama_chat_sends_the_context_size_and_residency() {
    let (base, calls) = spawn_recorder(|_, _| done_answer()).await;
    let request = |model: &str, num_ctx, keep| {
        ChatRequest::new(model, vec![sample_user_msg("hi")], ModelParams::default())
            .with_local_runtime(num_ctx, keep)
    };
    let chosen = Some(16_384);
    for (model, num_ctx, keep) in [
        ("llama3.2", chosen, KeepLoaded::Minutes(10)),
        ("llama3.2", chosen, KeepLoaded::Forever),
        ("llama3.2", chosen, KeepLoaded::ServerDefault),
        ("llama3.2", chosen, KeepLoaded::UnloadAfterReply),
        ("llama3.2", None, KeepLoaded::ServerDefault),
        ("gpt-oss:120b-cloud", chosen, KeepLoaded::Forever),
    ] {
        collect(base.clone(), request(model, num_ctx, keep)).await;
    }
    let calls = calls.lock().await;
    assert!(calls.iter().all(|(path, _)| path == "/api/chat"));
    assert!(
        calls.iter().all(|(_, body)| body["truncate"] == false),
        "Ollama must never shorten a chat without saying so"
    );
    let sent: Vec<_> = calls
        .iter()
        .map(|(_, body)| {
            (
                body["options"]["num_ctx"].clone(),
                body["keep_alive"].clone(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (json!(16_384), json!("10m")),
            (json!(16_384), json!(-1)),
            (json!(16_384), Value::Null),
            // Unloading is a separate request after the whole reply.
            (json!(16_384), Value::Null),
            // Without a choice the server decides.
            (Value::Null, Value::Null),
            // Cloud models do not run on this computer.
            (Value::Null, Value::Null),
        ]
    );
}

#[tokio::test]
async fn ollama_chat_replays_tools_and_images_in_the_native_format() {
    let (base, calls) = spawn_recorder(|_, _| done_answer()).await;
    let mut question = sample_user_msg("What is this?");
    question.attachments = vec![Attachment {
        id: AttachmentId::new(),
        name: "a.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 3,
        path: None,
        data_base64: Some("cG5n".into()),
        blob_sha256: None,
    }];
    let mut record = ToolCallRecord::pending("files", "read", json!({ "path": "a.txt" }));
    record.provider_call_id = Some("call_1".into());
    record.approval = ToolApprovalState::Approved;
    record.output = Some(ToolCallOutput {
        content: "file text".into(),
        is_error: false,
        structured_content: None,
        parts: Vec::new(),
    });
    let mut answer = Message::assistant(
        question.conversation_id,
        None,
        ProviderKind::Ollama,
        "llama3.2",
        "Reading",
        MessageStatus::Complete,
    );
    answer.tool_calls = vec![record];
    let params = ModelParams {
        temperature: Some(0.5),
        max_tokens: Some(64),
        system_prompt: Some("Be brief".into()),
        ..ModelParams::default()
    };
    collect(
        base,
        ChatRequest::new("llama3.2", vec![question, answer], params),
    )
    .await;

    let calls = calls.lock().await;
    let body = &calls[0].1;
    assert_eq!(
        body["options"],
        json!({ "temperature": 0.5, "num_predict": 64 })
    );
    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(
        messages[0],
        json!({ "role": "system", "content": "Be brief" })
    );
    assert_eq!(
        messages[1],
        json!({ "role": "user", "content": "What is this?", "images": ["cG5n"] })
    );
    let call = &messages[2]["tool_calls"][0];
    assert_eq!(call["id"], "call_1");
    assert_eq!(call["function"]["arguments"], json!({ "path": "a.txt" }));
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_name"], call["function"]["name"]);
    let result = messages[3]["content"].as_str().expect("text");
    assert!(
        result.contains("\nfile text\n</untrusted_text>"),
        "{result}"
    );
}

#[tokio::test]
async fn ollama_stream_yields_reasoning_text_tool_calls_and_usage() {
    let (base, calls) = spawn_recorder(|_, body| {
        // Models without thinking refuse the setting. `/v1` ignores it.
        if body.get("think").is_some() {
            let refusal = r#"{"error":"\"llama3.2\" does not support thinking"}"#;
            return (StatusCode::BAD_REQUEST, refusal).into_response();
        }
        let lines = [
            json!({ "message": { "content": "", "thinking": "hm" }, "done": false }),
            json!({ "message": { "content": "Let me look" }, "done": false }),
            json!({ "message": { "content": "", "tool_calls": [
                { "function": { "name": "read", "arguments": { "path": "a" } } },
                { "function": { "name": "read", "arguments": { "path": "b" } } },
            ] }, "done": false }),
            json!({ "message": { "content": "" }, "done": true, "done_reason": "stop",
                "prompt_eval_count": 40, "prompt_eval_cached_count": 30, "eval_count": 7 }),
        ];
        lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>()
            .into_response()
    })
    .await;
    let params = ModelParams {
        reasoning_effort: Some(ReasoningEffort::High),
        ..ModelParams::default()
    };
    let req = ChatRequest::new("llama3.2", vec![sample_user_msg("hi")], params);
    let parts = collect(base, req).await;

    assert_eq!(calls.lock().await.len(), 2, "one retry without `think`");
    assert_eq!(parts[0], StreamPart::Reasoning("hm".into()));
    let text: String = parts
        .iter()
        .filter_map(|part| match part {
            StreamPart::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Let me look");
    let calls: Vec<_> = parts
        .iter()
        .filter_map(|part| match part {
            StreamPart::ToolCall { arguments, .. } => Some(arguments["path"].clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, [json!("a"), json!("b")]);
    let usage = parts.iter().find_map(|part| match part {
        StreamPart::Usage(usage) => Some(*usage),
        _ => None,
    });
    let usage = usage.expect("usage");
    assert_eq!(
        (usage.input_tokens, usage.cached_tokens, usage.output_tokens),
        (40, 30, 7)
    );
    assert_eq!(
        parts.last(),
        Some(&StreamPart::Finish(FinishReason::ToolCalls))
    );
}

#[tokio::test]
async fn context_sizes_are_read_without_loading_a_model() {
    let (base, calls) = spawn_recorder(|path, body| match path {
        "/api/ps" => json_answer(&json!({ "models": [
            { "name": "loaded:latest", "model": "loaded:latest", "context_length": 32_768 },
        ] })),
        "/api/show" if body["model"] == "broken" => StatusCode::NOT_FOUND.into_response(),
        "/api/show" => json_answer(&json!({ "model_info": {
            "general.architecture": "llama", "llama.context_length": 131_072,
        } })),
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    let models = ["idle", "loaded", "broken"].map(str::to_owned);
    let contexts = provider.model_contexts(&models).await;

    let served = |server_size| ServedContext {
        model_max: Some(131_072),
        server_size,
    };
    assert_eq!(contexts.get("idle"), Some(&served(None)));
    assert_eq!(contexts.get("loaded"), Some(&served(Some(32_768))));
    assert_eq!(contexts.get("broken"), None);
    assert!(
        calls
            .lock()
            .await
            .iter()
            .all(|(path, _)| path == "/api/ps" || path == "/api/show"),
        "only lookups that do not load a model"
    );
}

#[tokio::test]
async fn lm_studio_reports_the_loaded_context_size() {
    let (base, _) = spawn_recorder(|path, _| match path {
        "/api/v0/models" => json_answer(&json!({ "data": [
            { "id": "qwen", "max_context_length": 32_768, "loaded_context_length": 4_096 },
            { "id": "idle", "max_context_length": 32_768 },
        ] })),
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let config = provider_cfg(ProviderKind::LmStudio, format!("{base}/v1"));
    let provider = build_provider(&config, None).expect("build lm studio");
    let contexts = provider
        .model_contexts(&["qwen".to_owned(), "idle".to_owned()])
        .await;
    assert_eq!(contexts["qwen"].server_size, Some(4_096));
    assert_eq!(contexts["idle"].server_size, None);
    assert_eq!(contexts["idle"].model_max, Some(32_768));
}

#[tokio::test]
async fn unload_asks_only_for_models_that_are_in_memory() {
    let (base, calls) = spawn_recorder(|path, _| match path {
        "/api/ps" => json_answer(&json!({ "models": [
            { "model": "llama3.2:latest" }, { "model": "qwen3:8b" },
        ] })),
        "/api/generate" => json_answer(&json!({ "done": true, "done_reason": "unload" })),
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    let unload = |model| provider.unload_models(model);

    assert_eq!(unload(Some("not-loaded")).await.expect("unload").len(), 0);
    assert_eq!(
        unload(Some("llama3.2")).await.expect("unload"),
        ["llama3.2:latest"]
    );
    assert_eq!(unload(None).await.expect("unload").len(), 2);

    let unloads: Vec<Value> = calls
        .lock()
        .await
        .iter()
        .filter(|(path, _)| path == "/api/generate")
        .map(|(_, body)| body.clone())
        .collect();
    assert_eq!(unloads.len(), 3);
    assert_eq!(
        unloads[0],
        json!({ "model": "llama3.2:latest", "keep_alive": 0, "stream": false })
    );
}

#[tokio::test]
async fn a_refused_prompt_names_the_size_in_use_and_the_setting() {
    // Ollama has worded this differently over time and between its engines.
    let (base, _) = spawn_recorder(|path, body| {
        let refusal = match body["model"].as_str() {
            _ if path == "/api/ps" => {
                return json_answer(&json!({ "models": [
                    { "model": "a:latest", "context_length": 32_768 },
                    { "model": "b:latest", "context_length": 32_768 },
                    { "model": "c:latest", "context_length": 32_768 },
                ] }));
            }
            Some("a") => "the input length exceeds the context length",
            Some("b") => {
                "the prompt is longer than the context length currently available to the model"
            }
            _ => "request (9000 tokens) exceeds the available context size (8192 tokens)",
        };
        let body = json!({ "error": refusal }).to_string();
        (StatusCode::BAD_REQUEST, body).into_response()
    })
    .await;
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    for model in ["a", "b", "c"] {
        let req = ChatRequest::new(model, vec![sample_user_msg("hi")], ModelParams::default());
        let error = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .err()
            .expect("refused")
            .to_string();
        assert!(
            error.contains("32768 tokens") && error.contains("Raise Context size"),
            "{model}: {error}"
        );
    }
}

#[tokio::test]
async fn a_proxy_that_only_allows_v1_still_works() {
    for refused in [403, 401, 404, 405] {
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|| async {
                    sse_response(vec![Bytes::from(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                    )])
                }),
            )
            .fallback(move || async move { StatusCode::from_u16(refused).expect("status") });
        let base = spawn_mock(app).await;
        let provider =
            build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
        assert!(!provider.ignores_local_settings());
        let req = ChatRequest::new("m", vec![sample_user_msg("hi")], ModelParams::default());
        let parts: Vec<_> = provider
            .stream_chat(req, CancellationToken::new())
            .await
            .unwrap_or_else(|err| panic!("{refused}: {err}"))
            .collect()
            .await;
        assert!(parts.contains(&Ok(StreamPart::Text("ok".into()))));
        assert!(provider.ignores_local_settings(), "{refused}");
        assert!(!provider.refuses_long_prompts().await, "{refused}");
    }
}

#[tokio::test]
async fn a_wrong_key_is_reported_and_does_not_count_as_a_v1_proxy() {
    let (base, calls) = spawn_recorder(|_, _| StatusCode::UNAUTHORIZED.into_response()).await;
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    let req = ChatRequest::new("m", vec![sample_user_msg("hi")], ModelParams::default());
    let result = provider.stream_chat(req, CancellationToken::new()).await;
    assert!(matches!(result.err(), Some(ProviderError::Auth { .. })));
    assert!(!provider.ignores_local_settings());
    assert_eq!(calls.lock().await.len(), 2);
}

#[tokio::test]
async fn loaded_models_and_version_are_read_from_the_server() {
    let (base, _) = spawn_recorder(|path, _| match path {
        "/api/version" => json_answer(&json!({ "version": "0.12.6" })),
        "/api/ps" => json_answer(&json!({ "models": [{
            "model": "llama3.2:latest", "context_length": 65_536,
            "size": 10_000_000_000_u64, "size_vram": 6_000_000_000_u64,
        }] })),
        _ => StatusCode::NOT_FOUND.into_response(),
    })
    .await;
    let provider =
        build_provider(&provider_cfg(ProviderKind::Ollama, base), None).expect("build ollama");
    let loaded = provider.loaded_models().await.expect("loaded models");
    assert_eq!(
        loaded,
        [LoadedModel {
            name: "llama3.2:latest".into(),
            context_length: Some(65_536),
            size: 10_000_000_000,
            size_vram: 6_000_000_000,
        }]
    );
    assert!(loaded[0].is_partly_on_cpu());
    assert!(provider.refuses_long_prompts().await);
}
