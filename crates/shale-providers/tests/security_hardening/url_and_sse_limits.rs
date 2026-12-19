use super::*;

// ---------------------------------------------------------------------------
// 1. SSRF, cloud metadata, userinfo, and HTTPS enforcement
// ---------------------------------------------------------------------------

#[test]
fn ssrf_rejects_cloud_metadata_link_local_and_unspecified_ips() {
    let blocked_urls = [
        "http://169.254.169.254/latest/meta-data",
        "https://169.254.169.254/v1",
        "https://169.254.0.1/v1",
        "https://[fe80::1]/v1",
        "https://[febf::abcd]/v1",
        "http://0.0.0.0:8000/v1",
        "https://0.0.0.0/v1",
        "http://[::]:8000/v1",
        "https://[::]/v1",
        "https://[::ffff:169.254.169.254]/v1",
        "https://[::ffff:0.0.0.0]/v1",
        "https://metadata.google.internal/computeMetadata/v1",
        "https://metadata.goog/v1",
        "https://metadata.aws.internal/v1",
    ];
    let kinds = [
        ProviderKind::OpenAiCompatible,
        ProviderKind::OpenAi,
        ProviderKind::Anthropic,
        ProviderKind::Google,
    ];
    for kind in kinds {
        for url in blocked_urls {
            let err = build_provider(&cfg(kind, url), Some(SecretKey::new("sk-test")))
                .err()
                .unwrap_or_else(|| panic!("expected SSRF block for {kind:?} -> {url}"));
            assert!(
                matches!(err, ProviderError::InvalidConfig(_)),
                "unexpected error for {url}: {err:?}"
            );
        }
    }
}

#[test]
fn url_rejects_embedded_userinfo_and_control_characters() {
    let canary_pass = "CANARY_EMBEDDED_PASS_9988";
    let bad_urls = [
        format!("https://admin:{canary_pass}@api.example.com/v1"),
        format!("https://{canary_pass}@api.example.com/v1"),
        "https://@api.example.com/v1".to_owned(),
        "https://:@api.example.com/v1".to_owned(),
        format!("https://api.example.com/v1?key={canary_pass}"),
        "https://api.example.com/v1#fragment".to_owned(),
        "https://api.example\r\n.com/v1".to_owned(),
        "https://api.example.com/\0v1".to_owned(),
        "file:///etc/passwd".to_owned(),
        "gopher://127.0.0.1:6379/_INFO".to_owned(),
    ];

    for url in &bad_urls {
        let err = build_provider(
            &cfg(ProviderKind::OpenAiCompatible, url),
            Some(SecretKey::new("sk-test")),
        )
        .err()
        .unwrap_or_else(|| panic!("expected rejection for {url:?}"));
        assert!(matches!(err, ProviderError::InvalidConfig(_)));
        assert!(
            !err.to_string().contains(canary_pass),
            "credential leaked in error: {err}"
        );
    }
}

#[test]
fn url_requires_https_for_non_loopback_custom_endpoints_and_allows_loopback() {
    // Plaintext remote / LAN custom endpoints must fail even without an API key.
    for url in [
        "http://api.example.com/v1",
        "http://192.168.1.42:8000/v1",
        "http://10.0.0.9:8000/v1",
        "http://llm.internal.corp/v1",
    ] {
        assert!(
            matches!(
                build_provider(&cfg(ProviderKind::OpenAiCompatible, url), None),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected plaintext non-loopback rejection for {url}"
        );
        assert!(
            matches!(
                build_provider(
                    &cfg(ProviderKind::OpenAiCompatible, url),
                    Some(SecretKey::new("sk-key"))
                ),
                Err(ProviderError::InvalidConfig(_))
            ),
            "expected plaintext non-loopback rejection with key for {url}"
        );
    }

    // HTTPS custom endpoints and explicit loopback endpoints must succeed.
    for url in [
        "https://api.example.com/v1",
        "https://192.168.1.42:8000/v1",
        "http://127.0.0.1:8080/v1",
        "http://[::1]:8080/v1",
        "http://localhost:8080/v1",
    ] {
        assert!(
            build_provider(&cfg(ProviderKind::OpenAiCompatible, url), None).is_ok(),
            "expected allowed URL: {url}"
        );
    }

    // Local Ollama / LM Studio on LAN HTTP remains allowed.
    assert!(
        build_provider(
            &cfg(ProviderKind::Ollama, "http://192.168.1.42:11434"),
            None
        )
        .is_ok()
    );
    assert!(
        build_provider(
            &cfg(ProviderKind::LmStudio, "http://127.0.0.1:1234/v1"),
            None
        )
        .is_ok()
    );
}

// ---------------------------------------------------------------------------
// 2. SSE parser resilience & DoS caps
// ---------------------------------------------------------------------------

#[test]
fn sse_parser_survives_malformed_and_truncated_utf8_bytes() {
    let mut parser = SseParser::new();
    // Invalid UTF-8 bytes, truncated 4-byte sequence, lone continuation bytes, followed by valid event.
    let mut raw = Vec::new();
    raw.extend_from_slice(b"data: ");
    raw.extend_from_slice(&[0xff, 0xfe, 0x80, 0xf0, 0x9f]);
    raw.extend_from_slice(b"\n\ndata: valid-after-garbage\n\n");

    let mut events = Vec::new();
    for chunk in raw.chunks(2) {
        events.extend(parser.push(chunk).expect("lossy utf-8 must not fail"));
    }
    if let Some(ev) = parser.finish().expect("finish must succeed") {
        events.push(ev);
    }
    assert_eq!(events.len(), 2);
    assert!(events[0].data.contains('\u{fffd}'));
    assert_eq!(events[1].data, "valid-after-garbage");
}

#[test]
fn sse_parser_enforces_single_line_dos_cap() {
    // 1. Unterminated line exceeding MAX_LINE_BYTES.
    let mut parser = SseParser::new();
    let chunk = vec![b'a'; 1024 * 1024];
    let mut hit_err = None;
    for _ in 0..10 {
        if let Err(e) = parser.push(&chunk) {
            hit_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(hit_err, Some(ProviderError::Protocol(ref m)) if m.contains("SSE line exceeds")),
        "expected line cap error, got {hit_err:?}"
    );

    // 2. Single chunk containing a newline-terminated line exceeding MAX_LINE_BYTES.
    let mut parser2 = SseParser::new();
    let mut huge_line = vec![b'x'; MAX_LINE_BYTES + 16];
    huge_line.push(b'\n');
    let err = parser2
        .push(&huge_line)
        .expect_err("newline-terminated huge line must also be rejected");
    assert!(matches!(err, ProviderError::Protocol(_)));
}

#[test]
fn sse_parser_enforces_multiline_event_data_dos_cap() {
    let mut parser = SseParser::new();
    // Each line is 256 KiB (well under MAX_LINE_BYTES), but without a blank line
    // terminator, accumulated data exceeds MAX_EVENT_BYTES (8 MiB).
    let mut line = Vec::with_capacity(256 * 1024 + 8);
    line.extend_from_slice(b"data: ");
    line.resize(line.len() + 256 * 1024, b'z');
    line.push(b'\n');

    let mut hit_err = None;
    let iterations = (MAX_EVENT_BYTES / (256 * 1024)) + 4;
    for _ in 0..iterations {
        if let Err(e) = parser.push(&line) {
            hit_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(hit_err, Some(ProviderError::Protocol(ref m)) if m.contains("SSE event data exceeds")),
        "expected multi-line event cap error, got {hit_err:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Tool-call DoS bounds across OpenAI, Anthropic, and Gemini
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_enforces_tool_call_argument_size_cap() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            // Stream 64 KiB argument deltas until > MAX_TOOL_CALL_ARG_BYTES (512 KiB).
            let mut chunks = Vec::new();
            chunks.push(Bytes::from(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_big\",\"function\":{\"name\":\"write_file\",\"arguments\":\"\"}}]}}]}\n\n",
            ));
            let piece = "a".repeat(64 * 1024);
            let event = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"function\":{{\"arguments\":\"{piece}\"}}}}]}}}}]}}\n\n"
            );
            for _ in 0..((MAX_TOOL_CALL_ARG_BYTES / (64 * 1024)) + 2) {
                chunks.push(Bytes::from(event.clone()));
            }
            chunks.push(Bytes::from("data: [DONE]\n\n"));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "expected argument size cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn openai_enforces_max_concurrent_tool_calls_per_turn() {
    let app = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let mut chunks = Vec::new();
            for i in 0..=MAX_TOOL_CALLS_PER_TURN {
                chunks.push(Bytes::from(format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":{i},\"id\":\"call_{i}\",\"function\":{{\"name\":\"noop\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n"
                )));
            }
            chunks.push(Bytes::from("data: [DONE]\n\n"));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::OpenAi, format!("{base}/v1")),
        Some(SecretKey::new("sk-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "gpt-4.1",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "expected >64 tool calls cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn anthropic_enforces_tool_call_argument_size_cap() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let mut chunks = vec![
                Bytes::from("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n"),
                Bytes::from("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"run\"}}\n\n"),
            ];
            let piece = "b".repeat(64 * 1024);
            let delta = format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{piece}\"}}}}\n\n"
            );
            for _ in 0..((MAX_TOOL_CALL_ARG_BYTES / (64 * 1024)) + 2) {
                chunks.push(Bytes::from(delta.clone()));
            }
            chunks.push(Bytes::from(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "expected Anthropic arg cap error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn anthropic_enforces_max_concurrent_tool_calls_per_turn() {
    let app = Router::new().route(
        "/v1/messages",
        post(|| async {
            let mut chunks = vec![Bytes::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\n",
            )];
            for i in 0..=MAX_TOOL_CALLS_PER_TURN {
                chunks.push(Bytes::from(format!(
                    "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"tool_use\",\"id\":\"tu_{i}\",\"name\":\"noop\"}}}}\n\n\
                     event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":{i}}}\n\n"
                )));
            }
            chunks.push(Bytes::from(
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            ));
            sse_response(chunks)
        }),
    );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Anthropic, format!("{base}/v1")),
        Some(SecretKey::new("sk-ant-test")),
    )
    .unwrap();
    let req = ChatRequest::new(
        "claude-sonnet-4-20250514",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req, CancellationToken::new())
        .await
        .unwrap();

    let mut saw_err = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            saw_err = Some(e);
            break;
        }
    }
    assert!(
        matches!(saw_err, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "expected Anthropic >64 tool calls error, got {saw_err:?}"
    );
}

#[tokio::test]
async fn gemini_enforces_tool_call_count_and_arg_size_caps() {
    let app = Router::new()
        .route(
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
            post(|| async {
                let parts: Vec<Value> = (0..=MAX_TOOL_CALLS_PER_TURN)
                    .map(|i| json!({ "functionCall": { "name": "noop", "args": { "i": i } } }))
                    .collect();
                let payload = json!({
                    "candidates": [{
                        "content": { "parts": parts },
                        "finishReason": "STOP"
                    }]
                });
                sse_response(vec![Bytes::from(format!("data: {payload}\n\n"))])
            }),
        )
        .route(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            post(|| async {
                let huge = "x".repeat(MAX_TOOL_CALL_ARG_BYTES + 1024);
                let payload = json!({
                    "candidates": [{
                        "content": { "parts": [{ "functionCall": { "name": "noop", "args": { "blob": huge } } }] },
                        "finishReason": "STOP"
                    }]
                });
                sse_response(vec![Bytes::from(format!("data: {payload}\n\n"))])
            }),
        );

    let base = spawn_mock(app).await;
    let provider = build_provider(
        &cfg(ProviderKind::Google, format!("{base}/v1beta")),
        Some(SecretKey::new("AIza-test-key")),
    )
    .unwrap();

    // >64 tool calls rejected
    let req_many = ChatRequest::new(
        "gemini-2.5-flash",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req_many, CancellationToken::new())
        .await
        .unwrap();
    let mut err_many = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            err_many = Some(e);
            break;
        }
    }
    assert!(
        matches!(err_many, Some(ProviderError::Protocol(ref m)) if m.contains("tool calls per turn exceed")),
        "got {err_many:?}"
    );

    // Oversized args rejected
    let req_big = ChatRequest::new(
        "gemini-2.5-pro",
        vec![user_msg_with_attachments("go", vec![])],
        ModelParams::default(),
    );
    let mut stream = provider
        .stream_chat(req_big, CancellationToken::new())
        .await
        .unwrap();
    let mut err_big = None;
    while let Some(item) = stream.next().await {
        if let Err(e) = item {
            err_big = Some(e);
            break;
        }
    }
    assert!(
        matches!(err_big, Some(ProviderError::Protocol(ref m)) if m.contains("arguments exceed")),
        "got {err_big:?}"
    );
}
