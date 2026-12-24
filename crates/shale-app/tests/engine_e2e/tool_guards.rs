use super::helpers::*;
use super::*;

#[tokio::test]
async fn mcp_subprocess_crash_emits_mcp_servers_updated_with_error_status() {
    let tmp = tempfile::tempdir().unwrap();
    let crash_flag = tmp.path().join("trigger_crash");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("crash-test-mcp", &crash_flag),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "crash-test-mcp"
                    && matches!(st, shale_core::McpServerStatus::Connected { tool_count: 2 })
            }) && tools
                .iter()
                .filter(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID)
                .count()
                == 2 =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // Trigger an abrupt subprocess exit (`os._exit(1)`) without any engine command.
    std::fs::write(&crash_flag, "boom").unwrap();

    // The engine's background `subscribe_changes()` listener must emit McpServersUpdated
    // with Error/Disconnected status and zero exposed tools.
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "crash-test-mcp"
                    && matches!(
                        st,
                        shale_core::McpServerStatus::Error(_)
                            | shale_core::McpServerStatus::Disconnected
                    )
            }) && tools
                .iter()
                .all(|t| t.server_id == shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    handle.shutdown();
}

/// Issue #127: a tool call that reaches the output limit must not be executed,
/// even when the argument prefix is valid JSON. The turn ends as a stream error
/// and the provider is not asked for another round.
#[tokio::test]
async fn length_truncated_tool_call_is_not_executed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind truncated tool mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let arguments = serde_json::json!({"path": "notes.txt"}).to_string();
                let chunk1 = serde_json::json!({
                    "id": "chatcmpl-trunc",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_trunc",
                                "type": "function",
                                "function": { "name": wire_name, "arguments": arguments }
                            }]
                        },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let chunk2 = serde_json::json!({
                    "id": "chatcmpl-trunc",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
                    "usage": { "prompt_tokens": 8, "completion_tokens": 40 }
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt with a long body.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("truncated tool call must not be sent for approval or execution")
        }
        CoreEvent::StreamFinished { .. } => {
            panic!("truncated tool turn must not finish as a successful generation")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
            ..
        } if conversation_id == conv_id => {
            assert!(
                error.contains("token limit"),
                "user must learn the output was cut off, got {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "the tool loop must not continue after an output-limit cutoff"
    );
    assert!(
        !call_log.exists(),
        "MCP tools/call must not run for a truncated tool call"
    );

    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::CostSummaryUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => {
            assert!(
                err.contains("token limit"),
                "persisted error should explain the cutoff, got {err}"
            );
        }
        other => panic!("expected persisted error status, got {other:?}"),
    }
    assert_eq!(
        persisted.usage.map(|usage| usage.output_tokens),
        Some(40),
        "truncated tool turns must keep the provider usage"
    );
    assert_eq!(persisted.tool_calls.len(), 1);
    let call = &persisted.tool_calls[0];
    assert_eq!(call.tool_name, "write_file");
    assert_eq!(call.arguments, serde_json::json!({"path": "notes.txt"}));
    let output = call.output.as_ref().expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("token limit"));
    assert!(matches!(
        call.approval,
        shale_core::ToolApprovalState::Denied { .. }
    ));

    handle.shutdown();
    mock_task.abort();
}

/// A content-filter stop must not execute a tool call, even when its arguments
/// are a complete JSON object.
#[tokio::test]
async fn content_filter_tool_call_is_not_executed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind content-filter mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let arguments = serde_json::json!({"path": "notes.txt"}).to_string();
                let chunk1 = serde_json::json!({
                    "id": "chatcmpl-filter",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_filter",
                                "type": "function",
                                "function": { "name": wire_name, "arguments": arguments }
                            }]
                        },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let chunk2 = serde_json::json!({
                    "id": "chatcmpl-filter",
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "content_filter" }],
                    "usage": { "prompt_tokens": 4, "completion_tokens": 9 }
                });
                let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("content-filtered tool call must not be sent for approval")
        }
        CoreEvent::StreamFinished { .. } => {
            panic!("content-filtered tool turn must not finish as a successful generation")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
            ..
        } if conversation_id == conv_id => {
            assert!(
                error.contains("content filter"),
                "user must learn the turn was filtered, got {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(!call_log.exists(), "MCP tools/call must not run");

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => assert!(err.contains("content filter"), "{err}"),
        other => panic!("expected persisted error status, got {other:?}"),
    }
    assert_eq!(persisted.tool_calls.len(), 1);
    assert_eq!(
        persisted.tool_calls[0].arguments,
        serde_json::json!({"path": "notes.txt"})
    );
    let output = persisted.tool_calls[0]
        .output
        .as_ref()
        .expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("content filter"));

    handle.shutdown();
    mock_task.abort();
}

/// A normal `tool_calls` finish with non-object arguments must not execute the
/// tool. The error result is sent back so the model can repair the call.
#[tokio::test]
async fn invalid_tool_arguments_are_refused_and_the_loop_continues() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind invalid-args mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                let n = requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                .map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let sse = if n == 0 {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-bad",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_bad",
                                    "type": "function",
                                    "function": { "name": wire_name, "arguments": "{\"path\":" }
                                }]
                            },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-bad",
                        "object": "chat.completion.chunk",
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
                    });
                    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                } else {
                    let chunk = serde_json::json!({
                        "id": "chatcmpl-repair",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": "I could not complete that tool call." },
                            "finish_reason": "stop"
                        }]
                    });
                    format!("data: {chunk}\n\ndata: [DONE]\n\n")
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("incomplete tool arguments must not be sent for approval")
        }
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => {
            panic!("repair round should finish, got stream error: {error}")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert!(!call_log.exists(), "MCP tools/call must not run");
    let persisted = store.get_message(message_id).unwrap();
    assert!(persisted.content.contains("could not complete"));
    assert_eq!(persisted.tool_calls.len(), 1);
    let output = persisted.tool_calls[0]
        .output
        .as_ref()
        .expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("not a JSON object"));

    handle.shutdown();
    mock_task.abort();
}

/// Issue #341: Anthropic `stop_reason = "model_context_window_exceeded"` is a
/// length truncation. Even when a valid `tool_use` block was emitted before the
/// stop, the engine must not ask for approval or execute the tool.
#[tokio::test]
async fn anthropic_context_window_exceeded_tool_call_is_not_executed() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind anthropic context-window mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                let wire_name = req_json
                    .get("tools")
                    .and_then(|t| t.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|item| {
                            item.get("name").and_then(|n| n.as_str()).map(str::to_owned)
                        })
                    })
                    .unwrap_or_else(|| "write_file".to_owned());
                let block_start = serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_ctx_341",
                        "name": wire_name,
                        "input": {}
                    }
                });
                let block_delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": serde_json::json!({"path": "notes.txt"}).to_string()
                    }
                });
                let block_stop = serde_json::json!({
                    "type": "content_block_stop",
                    "index": 0
                });
                let msg_delta = serde_json::json!({
                    "type": "message_delta",
                    "delta": { "stop_reason": "model_context_window_exceeded" },
                    "usage": { "output_tokens": 37 }
                });
                let msg_stop = serde_json::json!({ "type": "message_stop" });
                let sse = format!(
                    "event: content_block_start\ndata: {block_start}\n\n\
                     event: content_block_delta\ndata: {block_delta}\n\n\
                     event: content_block_stop\ndata: {block_stop}\n\n\
                     event: message_delta\ndata: {msg_delta}\n\n\
                     event: message_stop\ndata: {msg_stop}\n\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let call_log = tmp.path().join("tools-call.log");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    cfg.base_url = base_url.clone();
    cfg.enabled = true;
    let account = cfg.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    let provider_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic && p.base_url == base_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            account,
            api_key: SecretKey::new("sk-ant-test-341"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::Anthropic) => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SaveMcpServer {
            config: logging_stdio_mcp_config("mock-fs", &call_log),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { servers, tools }
            if servers.iter().any(|(cfg, st)| {
                cfg.id == "mock-fs" && matches!(st, shale_core::McpServerStatus::Connected { .. })
            }) && tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conv_id = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Write notes.txt.".into(),
            attachments: Vec::new(),
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-5".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested { .. } => {
            panic!("context-window truncated tool call must not be sent for approval or execution")
        }
        CoreEvent::StreamFinished { .. } => {
            panic!("context-window truncated tool turn must not finish as a successful generation")
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            message,
        } => panic!("persistence or engine error: {title}: {message}"),
        CoreEvent::StreamError {
            conversation_id,
            message_id,
            error,
            ..
        } if conversation_id == conv_id => {
            assert!(
                error.contains("token limit"),
                "user must learn the output was cut off, got {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "the tool loop must not continue after a context-window stop"
    );
    assert!(
        !call_log.exists(),
        "MCP tools/call must not run for a context-window truncated tool call"
    );

    let persisted = store.get_message(message_id).unwrap();
    match &persisted.status {
        MessageStatus::Error(err) => {
            assert!(
                err.contains("token limit"),
                "persisted error should explain the cutoff, got {err}"
            );
        }
        other => panic!("expected persisted error status, got {other:?}"),
    }
    assert_eq!(
        persisted.usage.map(|usage| usage.output_tokens),
        Some(37),
        "context-window truncated tool turns must keep provider usage"
    );
    assert_eq!(persisted.tool_calls.len(), 1);
    let call = &persisted.tool_calls[0];
    assert_eq!(call.tool_name, "write_file");
    assert_eq!(call.arguments, serde_json::json!({"path": "notes.txt"}));
    let output = call.output.as_ref().expect("error result");
    assert!(output.is_error);
    assert!(output.content.contains("token limit"));
    assert!(matches!(call.approval, ToolApprovalState::Denied { .. }));

    handle.shutdown();
    mock_task.abort();
}
