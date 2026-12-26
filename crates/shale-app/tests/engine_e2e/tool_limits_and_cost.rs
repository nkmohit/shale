use super::helpers::*;
use super::*;

#[tokio::test]
async fn fork_and_reimport_do_not_inflate_engine_cost_summary() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));

    let conv = shale_core::Conversation::new("E2E Cost Dedup");
    let conv_id = conv.id;
    let mut tree = shale_core::ConversationTree::new(conv);
    let u1 = tree
        .insert_message(shale_core::Message::user(
            conv_id,
            None,
            "Benchmark token accounting",
        ))
        .expect("insert user message");
    let mut a1 = shale_core::Message::assistant(
        conv_id,
        Some(u1),
        ProviderKind::OpenAi,
        "gpt-4o",
        "Token accounting verified.",
        MessageStatus::Complete,
    );
    a1.usage = Some(shale_core::TokenUsage {
        input_tokens: 1_000_000,
        output_tokens: 0,
        reasoning_tokens: 0,
        cached_tokens: 0,
        cache_creation_tokens: 0,
        provider_cost_usd: None,
    });
    a1.latency = Some(shale_core::ResponseLatency::from_metrics(110, 1_400, 100));
    let a1_id = tree.insert_message(a1).expect("insert assistant message");
    store.save_tree(&tree).expect("save original tree");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Baseline cost summary via engine.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let baseline = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(baseline.total_requests, 1);
    assert_eq!(baseline.total_usage.input_tokens, 1_000_000);
    assert!((baseline.total_cost_usd - 2.5).abs() < 1e-9);

    // Fork conversation via engine command.
    handle
        .send(AppCommand::ForkConversation {
            conversation_id: conv_id,
            pivot_message_id: a1_id,
            new_title: Some("E2E Cost Dedup (Fork)".into()),
        })
        .unwrap();
    let forked_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id != conv_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(forked_tree.len(), 2);
    for msg in forked_tree.all_messages() {
        assert_eq!(msg.usage, None);
        assert_eq!(msg.latency, None);
    }

    // Re-import the exported original conversation with skip_existing=false.
    let exported = shale_store::export_conversation_json(&tree).expect("export json");
    let dup_report = store
        .import_auto(
            exported.as_bytes(),
            shale_store::ImportOptions {
                skip_existing: false,
                ..shale_store::ImportOptions::default()
            },
        )
        .expect("re-import json");
    assert_eq!(dup_report.conversations_imported, 1);

    // Cost summary requested through the engine must remain identical (no double-counting).
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let after = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(after.total_requests, 1);
    assert_eq!(after.total_usage.input_tokens, 1_000_000);
    assert!((after.total_cost_usd - 2.5).abs() < 1e-9);

    drop(handle);
}

/// Issue #109: tool calls requested on the final allowed tool round must not be
/// silently dropped or marked `MessageStatus::Complete`. Each unexecuted call is
/// persisted and emitted as `Denied`, the turn finishes with `MessageStatus::Error`
/// (`CoreEvent::StreamError`), and a `Warning` notification is emitted.
#[tokio::test]
async fn last_round_tool_calls_are_recorded_denied_and_not_marked_complete() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let captured_bodies = Arc::new(tokio::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_srv = Arc::clone(&captured_bodies);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind max-tool-rounds mock");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let mock_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let requests = Arc::clone(&requests_srv);
            let captured = Arc::clone(&captured_srv);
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

                let req_num = requests.fetch_add(1, Ordering::SeqCst);
                let body = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
                captured.lock().await.push(req_json.clone());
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

                let sse = match req_num {
                    0 => {
                        let chunk1 = serde_json::json!({
                            "id": "chatcmpl-round-0",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "content": "Writing step 1...",
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_round_0",
                                        "type": "function",
                                        "function": {
                                            "name": wire_name,
                                            "arguments": serde_json::json!({"path": "step1.txt", "content": "one"}).to_string()
                                        }
                                    }]
                                },
                                "finish_reason": serde_json::Value::Null
                            }]
                        });
                        let chunk2 = serde_json::json!({
                            "id": "chatcmpl-round-0",
                            "object": "chat.completion.chunk",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
                        });
                        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                    }
                    1 => {
                        let chunk1 = serde_json::json!({
                            "id": "chatcmpl-round-1",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "content": "Now let me write step 2...",
                                    "tool_calls": [
                                        {
                                            "index": 0,
                                            "id": "call_round_1_a",
                                            "type": "function",
                                            "function": {
                                                "name": wire_name,
                                                "arguments": serde_json::json!({"path": "step2a.txt", "content": "two-a"}).to_string()
                                            }
                                        },
                                        {
                                            "index": 1,
                                            "id": "call_round_1_b",
                                            "type": "function",
                                            "function": {
                                                "name": wire_name,
                                                "arguments": serde_json::json!({"path": "step2b.txt", "content": "two-b"}).to_string()
                                            }
                                        }
                                    ]
                                },
                                "finish_reason": serde_json::Value::Null
                            }]
                        });
                        let chunk2 = serde_json::json!({
                            "id": "chatcmpl-round-1",
                            "object": "chat.completion.chunk",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                            "usage": { "prompt_tokens": 20, "completion_tokens": 7 }
                        });
                        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                    }
                    2 => {
                        let chunk1 = serde_json::json!({
                            "id": "chatcmpl-round-2",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "content": "Resuming step 2a...",
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_round_2",
                                        "type": "function",
                                        "function": {
                                            "name": wire_name,
                                            "arguments": serde_json::json!({"path": "step2a.txt", "content": "two-a"}).to_string()
                                        }
                                    }]
                                },
                                "finish_reason": serde_json::Value::Null
                            }]
                        });
                        let chunk2 = serde_json::json!({
                            "id": "chatcmpl-round-2",
                            "object": "chat.completion.chunk",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                            "usage": { "prompt_tokens": 30, "completion_tokens": 8 }
                        });
                        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                    }
                    _ => {
                        let chunk1 = serde_json::json!({
                            "id": "chatcmpl-round-3",
                            "object": "chat.completion.chunk",
                            "choices": [{
                                "index": 0,
                                "delta": { "content": "Finished after continue." },
                                "finish_reason": serde_json::Value::Null
                            }]
                        });
                        let chunk2 = serde_json::json!({
                            "id": "chatcmpl-round-3",
                            "object": "chat.completion.chunk",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                            "usage": { "prompt_tokens": 40, "completion_tokens": 10 }
                        });
                        format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
                    }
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
    let mut cfg = test_engine_config();
    cfg.max_tool_rounds = 2;
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        cfg,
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
            content: "Write multiple files in a loop.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    // Round 0 requests approval for call_round_0; approve it so the loop advances to round 1.
    let mut emitted_rounds = Vec::new();
    let (round0_msg_id, round0_call_id) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ToolRoundProgress {
                conversation_id,
                round,
                max_rounds,
                ..
            } if conversation_id == conv_id => {
                emitted_rounds.push((round, max_rounds));
                None
            }
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } if conversation_id == conv_id => {
                assert_eq!(tool_call.provider_call_id.as_deref(), Some("call_round_0"));
                Some((message_id, tool_call.id))
            }
            CoreEvent::StreamFinished { .. } => {
                panic!("turn must not finish before round 0 tool call runs")
            }
            _ => None,
        })
        .await;

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id: round0_msg_id,
            tool_call_id: round0_call_id,
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();

    // Round 1 hits max_tool_rounds (2) with 2 pending calls: must emit ToolRoundProgress,
    // Denied records, StreamFinished(EndedEarly(ToolRoundLimit)), and Warning notification.
    let mut emitted_denied_ids = Vec::new();
    let mut finished_msg_id = None;
    let mut warning_seen = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while finished_msg_id.is_none() || !warning_seen {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for StreamFinished and Warning notification");
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out receiving event")
            .expect("event channel closed");
        match ev {
            CoreEvent::ToolApprovalRequested { tool_call, .. } => {
                panic!(
                    "last-round tool call {:?} must not be sent for approval",
                    tool_call.provider_call_id
                );
            }
            CoreEvent::StreamError { error, .. } => {
                panic!("turn paused by max_tool_rounds must not emit StreamError: {error}");
            }
            CoreEvent::ToolRoundProgress {
                conversation_id,
                message_id,
                round,
                max_rounds,
            } if conversation_id == conv_id && message_id == round0_msg_id => {
                emitted_rounds.push((round, max_rounds));
            }
            CoreEvent::ToolCallUpdated {
                conversation_id,
                tool_call,
                ..
            } if conversation_id == conv_id => {
                if matches!(
                    &tool_call.approval,
                    shale_core::ToolApprovalState::Denied { reason }
                        if reason == "max tool rounds (2) reached"
                ) && let Some(pid) = tool_call.provider_call_id
                {
                    emitted_denied_ids.push(pid);
                }
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                status,
                ..
            } if conversation_id == conv_id => {
                assert_eq!(
                    status,
                    MessageStatus::EndedEarly(shale_core::StopReason::ToolRoundLimit {
                        limit: 2,
                        skipped_calls: 2,
                    })
                );
                finished_msg_id = Some(message_id);
            }
            CoreEvent::Notification {
                level: NotificationLevel::Warning,
                title,
                message,
            } if title == "Tool Round Limit Reached" => {
                assert!(
                    message.contains("max tool rounds (2) reached"),
                    "Warning notification should mention max tool rounds, got: {message}"
                );
                assert!(
                    message.contains("Continue"),
                    "Warning notification should direct user to Continue, got: {message}"
                );
                warning_seen = true;
            }
            CoreEvent::Notification {
                level: NotificationLevel::Error,
                title,
                message,
            } => panic!("unexpected error notification: {title}: {message}"),
            _ => {}
        }
    }

    let message_id = finished_msg_id.expect("StreamFinished message_id");
    assert_eq!(emitted_rounds, vec![(1, 2), (2, 2)]);
    assert_eq!(
        emitted_denied_ids,
        vec!["call_round_1_a".to_owned(), "call_round_1_b".to_owned()],
        "both last-round tool calls must be emitted as Denied"
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "engine must stop after round 1 (max_tool_rounds = 2)"
    );
    let logged = std::fs::read_to_string(&call_log).expect("round 0 tool call logged");
    assert!(
        logged.contains("step1.txt")
            && !logged.contains("step2a.txt")
            && !logged.contains("step2b.txt"),
        "only round 0 tool call should have executed, got: {logged}"
    );

    let persisted = store.get_message(message_id).unwrap();
    assert_eq!(
        persisted.status,
        MessageStatus::EndedEarly(shale_core::StopReason::ToolRoundLimit {
            limit: 2,
            skipped_calls: 2,
        })
    );
    assert!(persisted.status.can_continue());
    let usage = persisted.usage.expect("combined usage preserved");
    assert_eq!(usage.input_tokens, 30);
    assert_eq!(usage.output_tokens, 12);
    assert!(persisted.latency.is_some());

    assert_eq!(persisted.tool_calls.len(), 3);
    assert_eq!(
        persisted.tool_calls[0].provider_call_id.as_deref(),
        Some("call_round_0")
    );
    assert_eq!(
        persisted.tool_calls[0].approval,
        shale_core::ToolApprovalState::Approved
    );
    assert!(
        persisted.tool_calls[0]
            .output
            .as_ref()
            .is_some_and(|o| !o.is_error)
    );

    for (idx, (expected_pid, expected_path)) in [
        ("call_round_1_a", "step2a.txt"),
        ("call_round_1_b", "step2b.txt"),
    ]
    .into_iter()
    .enumerate()
    {
        let tc = &persisted.tool_calls[idx + 1];
        assert_eq!(tc.provider_call_id.as_deref(), Some(expected_pid));
        assert_eq!(tc.tool_name, "write_file");
        assert_eq!(tc.round_index, Some(1));
        assert_eq!(
            tc.arguments.get("path").and_then(|v| v.as_str()),
            Some(expected_path)
        );
        assert_eq!(
            tc.approval,
            shale_core::ToolApprovalState::Denied {
                reason: "max tool rounds (2) reached".to_owned(),
            }
        );
        let out = tc.output.as_ref().expect("denied output");
        assert!(out.is_error);
        assert_eq!(out.content, "max tool rounds (2) reached");
    }

    // Now click Continue: grants 2 fresh rounds on the same message without replaying step1.txt.
    handle
        .send(AppCommand::ContinueReply {
            conversation_id: conv_id,
            assistant_message_id: message_id,
            provider_id: None,
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let (continued_msg_id, round2_call_id) =
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } if conversation_id == conv_id => {
                assert_eq!(tool_call.provider_call_id.as_deref(), Some("call_round_2"));
                Some((message_id, tool_call.id))
            }
            CoreEvent::StreamError { error, .. } => {
                panic!("unexpected StreamError on ContinueReply: {error}")
            }
            _ => None,
        })
        .await;
    assert_eq!(continued_msg_id, message_id);

    handle
        .send(AppCommand::ApproveToolCall {
            conversation_id: conv_id,
            message_id,
            tool_call_id: round2_call_id,
            always_allow: false,
            shown_definition: None,
        })
        .unwrap();

    let mut continued_rounds = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for continued StreamFinished");
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out receiving event")
            .expect("event channel closed");
        match ev {
            CoreEvent::ToolRoundProgress {
                conversation_id,
                message_id: mid,
                round,
                max_rounds,
            } if conversation_id == conv_id && mid == message_id => {
                continued_rounds.push((round, max_rounds));
            }
            CoreEvent::StreamFinished {
                conversation_id,
                message_id: mid,
                status,
                ..
            } if conversation_id == conv_id && mid == message_id => {
                assert_eq!(status, MessageStatus::Complete);
                break;
            }
            CoreEvent::StreamError { error, .. } => {
                panic!("unexpected StreamError finishing continued turn: {error}")
            }
            _ => {}
        }
    }

    assert!(
        continued_rounds.contains(&(2, 2)),
        "expected fresh round progress (2, 2) after Continue, got {continued_rounds:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    let captured = captured_bodies.lock().await;
    let resume_req = serde_json::to_string(&captured[2]).unwrap();
    assert!(
        resume_req.contains("call_round_0")
            && resume_req.contains("call_round_1_a")
            && resume_req.contains("max tool rounds (2) reached")
            && resume_req.contains("2 additional tool rounds"),
        "continued request must preserve prior results, denied records, and budget note: {resume_req}"
    );

    let logged_after = std::fs::read_to_string(&call_log).expect("tool call log after continue");
    assert_eq!(logged_after.matches("step1.txt").count(), 1);
    assert_eq!(logged_after.matches("step2a.txt").count(), 1);
    assert_eq!(logged_after.matches("step2b.txt").count(), 0);

    let completed = store.get_message(message_id).unwrap();
    assert_eq!(completed.status, MessageStatus::Complete);
    assert!(completed.content.contains("Finished after continue."));
    assert_eq!(completed.tool_calls.len(), 4);
    assert_eq!(
        completed.tool_calls[3].provider_call_id.as_deref(),
        Some("call_round_2")
    );
    assert_eq!(completed.tool_calls[3].round_index, Some(2));
    assert_eq!(
        completed.tool_calls[3].approval,
        shale_core::ToolApprovalState::Approved
    );
    let final_usage = completed.usage.expect("combined usage after continue");
    assert_eq!(final_usage.input_tokens, 100);
    assert_eq!(final_usage.output_tokens, 30);

    handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn max_tool_rounds_preference_persists_and_controls_turn_limit() {
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_srv = Arc::clone(&requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind pref-rounds mock");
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
                let req_num = requests.fetch_add(1, Ordering::SeqCst);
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

                let chunk1 = serde_json::json!({
                    "id": format!("chatcmpl-pref-{req_num}"),
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": format!("call_pref_{req_num}"),
                                "type": "function",
                                "function": {
                                    "name": wire_name,
                                    "arguments": serde_json::json!({"path": format!("p{req_num}.txt"), "content": "x"}).to_string()
                                }
                            }]
                        },
                        "finish_reason": serde_json::Value::Null
                    }]
                });
                let chunk2 = serde_json::json!({
                    "id": format!("chatcmpl-pref-{req_num}"),
                    "object": "chat.completion.chunk",
                    "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                    "usage": { "prompt_tokens": 5, "completion_tokens": 5 }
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
    let call_log = tmp.path().join("pref-tools.log");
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

    // Set max_tool_rounds = 3 via preferences (clamping verified separately in shale-core).
    let prefs = shale_core::AppPreferences {
        max_tool_rounds: 3,
        ..shale_core::AppPreferences::default()
    };
    handle
        .send(AppCommand::SavePreferences {
            preferences: prefs,
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if preferences.max_tool_rounds == 3 => {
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
            content: "Loop until capped.".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    let mut seen_rounds = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .expect("timed out waiting for preference-capped turn");
        let ev = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out receiving event")
            .expect("event channel closed");
        match ev {
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                message_id,
                tool_call,
            } if conversation_id == conv_id => {
                handle
                    .send(AppCommand::ApproveToolCall {
                        conversation_id,
                        message_id,
                        tool_call_id: tool_call.id,
                        always_allow: false,
                        shown_definition: None,
                    })
                    .unwrap();
            }
            CoreEvent::ToolRoundProgress {
                conversation_id,
                round,
                max_rounds,
                ..
            } if conversation_id == conv_id => {
                seen_rounds.push((round, max_rounds));
            }
            CoreEvent::StreamFinished {
                conversation_id,
                status,
                ..
            } if conversation_id == conv_id => {
                assert_eq!(
                    status,
                    MessageStatus::EndedEarly(shale_core::StopReason::ToolRoundLimit {
                        limit: 3,
                        skipped_calls: 1,
                    })
                );
                break;
            }
            _ => {}
        }
    }

    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert_eq!(seen_rounds, vec![(1, 3), (2, 3), (3, 3)]);
    let stored = store
        .get_setting("ui.preferences.v1")
        .unwrap()
        .expect("saved preferences");
    let decoded = shale_core::AppPreferences::decode_stored(&stored);
    assert_eq!(decoded.preferences.max_tool_rounds, 3);

    handle.shutdown();
    mock_task.abort();
}

/// Issue #568: the server decides what a chat or an Arena column costs, at the moment of the
/// request. A local runtime is free, a gateway costs an unknown amount until the user sets a
/// price, and later changes do not touch earlier replies.
#[tokio::test]
async fn replies_of_custom_servers_keep_the_price_they_were_made_at() {
    const KIND: ProviderKind = ProviderKind::OpenAiCompatible;
    // Priced as hosted DeepSeek R1 by the table.
    const MODEL: &str = "DeepSeek-R1-Distill-Qwen-7B";

    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 24))
        .await
        .expect("spawn mock server");
    let card = |account: &str| ProviderConfig {
        base_url: mock.base_url_v1(),
        keychain_account: account.into(),
        display_name: account.into(),
        ..ProviderConfig::for_kind(KIND)
    };
    let local = card("provider:vllm");
    let gateway = card("provider:litellm");
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    for card in [&local, &gateway] {
        store.upsert_provider_config(card).unwrap();
    }
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // A short prompt, so that no background title request follows.
    let chat = |card: &ProviderConfig| AppCommand::SendMessage {
        preset_id: shale_core::ActivePreset::None,
        conversation_id: shale_core::ConversationId::new(),
        parent_id: None,
        content: "hello".into(),
        attachments: Vec::new(),
        provider_id: Some(card.id),
        provider: KIND,
        model_id: MODEL.into(),
        params: ModelParams::default(),
        use_knowledge: false,
    };
    let is_finished = |ev| matches!(ev, CoreEvent::StreamFinished { .. }).then_some(());
    // (requests, requests of unknown cost, cost in USD)
    let totals = || {
        let summary = store.compute_cost_summary().unwrap();
        (
            summary.total_requests,
            summary.unpriced_requests,
            summary.total_cost_usd,
        )
    };

    handle.send(chat(&local)).unwrap();
    recv_until(&mut rx, Duration::from_secs(10), is_finished).await;
    assert_eq!(totals(), (1, 0, 0.0), "chat on a local runtime");

    handle.send(chat(&gateway)).unwrap();
    recv_until(&mut rx, Duration::from_secs(10), is_finished).await;
    assert_eq!(totals(), (2, 1, 0.0), "chat on a gateway");

    let target = |card: &ProviderConfig| ArenaTarget {
        provider_id: Some(card.id),
        provider_kind: KIND,
        model_id: MODEL.into(),
        params: ModelParams::default(),
    };
    handle
        .send(AppCommand::RunArena {
            window_id: WindowId::new(),
            prompt: "Explain lifetimes.".into(),
            targets: vec![target(&local), target(&gateway)],
        })
        .unwrap();
    for _ in 0..2 {
        let (column_index, cost_usd) =
            recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
                CoreEvent::ArenaColumnFinished {
                    column_index,
                    cost_usd,
                    ..
                } => Some((column_index, cost_usd)),
                _ => None,
            })
            .await;
        assert_eq!(cost_usd, [Some(0.0), None][column_index]);
    }
    assert_eq!(totals(), (4, 2, 0.0), "Arena");

    // A price applies to later replies only, and a window that does not know it yet cannot
    // remove it by saving its own preferences.
    handle
        .send(AppCommand::SetProviderPrice {
            provider_id: gateway.id,
            base_url: gateway.base_url.clone(),
            rates: Some(shale_core::ModelPricing::new(0.0, 100_000.0)),
        })
        .unwrap();
    handle
        .send(AppCommand::SavePreferences {
            preferences: shale_core::AppPreferences {
                compact_density: true,
                ..shale_core::AppPreferences::default()
            },
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences } if preferences.compact_density => {
            assert_eq!(preferences.provider_prices.len(), 1);
            Some(())
        }
        _ => None,
    })
    .await;
    handle.send(chat(&gateway)).unwrap();
    let usage = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished { usage, .. } => usage,
        _ => None,
    })
    .await;
    // Ten cents per output token.
    let own_price_usd = usage.output_tokens as f64 * 100_000.0 / 1_000_000.0;
    assert_eq!(totals(), (5, 2, own_price_usd), "own price");

    // The same card now points to a hosted API. The stored replies stay as they are.
    handle
        .send(AppCommand::SaveProviderConfig {
            config: ProviderConfig {
                base_url: "https://llm.example.com/v1".into(),
                ..local.clone()
            },
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .any(|p| p.id == local.id && p.base_url.contains("example"))
            .then_some(()),
        _ => None,
    })
    .await;
    assert_eq!(totals(), (5, 2, own_price_usd), "after a move");

    handle.shutdown();
    mock.shutdown().await;
}

/// Issue #110: Arena runs must be included in `Store::compute_cost_summary` /
/// monthly spend analytics, emit updated `CoreEvent::CostSummaryUpdated` when
/// columns finish, and must not double-count when a winner is continued in chat.
#[tokio::test]
async fn arena_run_updates_cost_summary_and_continue_winner_does_not_double_count() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(400.0, 5, 24))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock.base_url_v1(), ProviderKind::OpenAi)
        .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAi,
            account: ProviderKind::OpenAi.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-arena-cost-110"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenAi) => Some(()),
        _ => None,
    })
    .await;

    // 1. Baseline cost summary is empty.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let baseline = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(baseline.total_requests, 0);
    assert!((baseline.total_cost_usd - 0.0).abs() < 1e-12);

    // 2. Run a 2-model Arena on priced OpenAI models.
    let prompt = "Explain borrow checker lifetimes concisely.".to_owned();
    let targets = vec![
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
        },
    ];
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: prompt.clone(),
            targets,
        })
        .unwrap();

    let session_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        _ => None,
    })
    .await;

    let mut finished_cols: HashMap<usize, (Option<shale_core::TokenUsage>, Option<f64>)> =
        HashMap::new();
    let mut col0_text = String::new();
    let mut latest_cost_summary = None;

    tokio::time::timeout(Duration::from_secs(10), async {
        while finished_cols.len() < 2
            || latest_cost_summary
                .as_ref()
                .is_none_or(|s: &shale_core::CostSummary| s.total_requests < 2)
        {
            match rx.recv().await.expect("channel closed") {
                CoreEvent::ArenaDelta {
                    session_id: sid,
                    column_index: 0,
                    text_delta,
                    ..
                } if sid == session_id => {
                    col0_text.push_str(&text_delta);
                }
                CoreEvent::ArenaColumnFinished {
                    session_id: sid,
                    column_index,
                    usage,
                    cost_usd,
                    status,
                    ..
                } if sid == session_id => {
                    assert_eq!(status, MessageStatus::Complete);
                    finished_cols.insert(column_index, (usage, cost_usd));
                }
                CoreEvent::CostSummaryUpdated { summary, .. } => {
                    latest_cost_summary = Some(summary);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for arena columns and automatic CostSummaryUpdated");

    let after_arena = latest_cost_summary.expect("automatic CostSummaryUpdated emitted");
    assert_eq!(after_arena.total_requests, 2);
    assert_eq!(after_arena.unpriced_requests, 0);
    assert!(
        after_arena.total_cost_usd > 0.0,
        "expected positive arena USD spend, got {}",
        after_arena.total_cost_usd
    );

    let expected_cost: f64 = finished_cols
        .values()
        .map(|(_, cost)| cost.expect("priced OpenAI column should have cost_usd"))
        .sum();
    let expected_input_tokens: u64 = finished_cols
        .values()
        .map(|(usage, _)| usage.expect("column usage").input_tokens)
        .sum();
    let expected_output_tokens: u64 = finished_cols
        .values()
        .map(|(usage, _)| usage.expect("column usage").output_tokens)
        .sum();
    assert!(
        (after_arena.total_cost_usd - expected_cost).abs() < 1e-12,
        "summary cost {} != sum of column costs {}",
        after_arena.total_cost_usd,
        expected_cost
    );
    assert_eq!(after_arena.total_usage.input_tokens, expected_input_tokens);
    assert_eq!(
        after_arena.total_usage.output_tokens,
        expected_output_tokens
    );
    assert!(
        after_arena
            .by_model
            .iter()
            .any(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4o")
    );
    assert!(
        after_arena
            .by_model
            .iter()
            .any(|r| r.provider_kind == ProviderKind::OpenAi && r.model_id == "gpt-4.1")
    );

    // 3. Pick winner and continue winner in chat (same command emitted by Arena UI).
    handle
        .send(AppCommand::PickArenaWinner {
            session_id,
            column_index: 0,
            blind: false,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ArenaWinnerPicked {
            session_id: sid,
            column_index: 0,
            blind: false,
        } if sid == session_id => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id: WindowId::new(),
            conversation_id: None,
            prompt,
            response: col0_text,
            reasoning: None,
            response_status: None,
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".into(),
            model_chosen: false,
            params: ModelParams::default(),
            usage: None,
            latency: None,
            pricing: None,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let promoted_tree = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(promoted_tree.len(), 2);

    // 4. Request cost summary again: continuing winner must NOT double-count.
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let after_continue = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => Some(summary),
        _ => None,
    })
    .await;
    assert_eq!(after_continue.total_requests, 2);
    assert!((after_continue.total_cost_usd - after_arena.total_cost_usd).abs() < 1e-12);
    assert_eq!(after_continue.total_usage, after_arena.total_usage);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn engine_cost_summary_filters_real_periods_and_preserves_monthly_summary() {
    let secrets: Arc<dyn shale_core::SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).unwrap());
    let now = chrono::Utc::now();

    let conv = shale_core::Conversation::new("Engine Cost Periods");
    store.create_conversation(&conv).unwrap();

    for (days_ago, input_tokens) in [(2_i64, 1_000_000_u64), (15, 2_000_000), (60, 4_000_000)] {
        let mut msg = shale_core::Message::assistant(
            conv.id,
            None,
            ProviderKind::OpenAi,
            "gpt-5.4",
            format!("msg {days_ago}d ago"),
            MessageStatus::Complete,
        );
        msg.created_at = now - chrono::Duration::days(days_ago);
        msg.usage = Some(shale_core::TokenUsage {
            input_tokens,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        });
        store.insert_message(&msg).unwrap();
    }

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let unit_cost_1m = shale_core::estimate_cost_for_model(
        ProviderKind::OpenAi,
        "gpt-5.4",
        &shale_core::TokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_creation_tokens: 0,
            provider_cost_usd: None,
        },
    )
    .expect("gpt-5.4 has pricing");

    // 7d: only 2d-ago message (1M input tokens)
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last7Days,
        })
        .unwrap();
    let (s7, m7) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last7Days,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s7.total_requests, 1);
    assert_eq!(s7.total_usage.input_tokens, 1_000_000);
    assert!((s7.total_cost_usd - unit_cost_1m).abs() < 1e-9);
    // The sidebar meter covers the calendar month, so which messages it includes
    // depends on today's date.
    let month_start = CostPeriod::ThisMonth.since(now).expect("month start");
    let month_millions: u64 = [(2_i64, 1_u64), (15, 2), (60, 4)]
        .into_iter()
        .filter(|(days_ago, _)| now - chrono::Duration::days(*days_ago) >= month_start)
        .map(|(_, millions)| millions)
        .sum();
    let m7 = m7.expect("monthly_summary populated for sidebar meter");
    assert_eq!(m7.total_usage.input_tokens, month_millions * 1_000_000);
    assert!((m7.total_cost_usd - month_millions as f64 * unit_cost_1m).abs() < 1e-9);

    // 30d: 2d + 15d messages (3M input tokens)
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::Last30Days,
        })
        .unwrap();
    let (s30, m30) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::Last30Days,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s30.total_requests, 2);
    assert_eq!(s30.total_usage.input_tokens, 3_000_000);
    assert!((s30.total_cost_usd - 3.0 * unit_cost_1m).abs() < 1e-9);
    assert_eq!(m30.expect("monthly_summary"), m7);

    // All: 2d + 15d + 60d messages (7M input tokens), while monthly is unchanged
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let (s_all, m_all) = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            monthly_summary,
        } => Some((summary, monthly_summary)),
        _ => None,
    })
    .await;
    assert_eq!(s_all.total_requests, 3);
    assert_eq!(s_all.total_usage.input_tokens, 7_000_000);
    assert!((s_all.total_cost_usd - 7.0 * unit_cost_1m).abs() < 1e-9);
    assert_eq!(m_all.expect("monthly_summary"), m7);

    drop(handle);
}
