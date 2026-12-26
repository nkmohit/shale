#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use shale_core::{ToolApprovalState, ToolCallId, ToolCallRecord};
use shale_mcp::{
    ApprovalError, MAX_ARGUMENT_BYTES, MAX_OUTPUT_BYTES, McpManager, TRUNCATION_MARKER,
};
use support::http_server::TestHttpServer;
use support::{StdioFixture, eventually, http_config};

#[tokio::test]
async fn pending_call_never_executes_until_approved_even_with_readonly_hint() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    // `read_file` advertises `annotations.readOnlyHint = true` on the server;
    // Shale MUST still require explicit approval and never execute early.
    let rec = ToolCallRecord::pending("fs", "read_file", json!({"path": "hello.txt"}));
    let id = manager.request_approval(rec).unwrap();

    let handle = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(5)).await }
    });

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fx.tool_call_count(),
        0,
        "server must not receive tools/call while Pending"
    );
    assert!(!handle.is_finished());

    // Now approve and verify execution succeeds.
    manager.approve(id).unwrap();
    let finished = handle.await.unwrap().unwrap();
    assert_eq!(finished.approval, ToolApprovalState::Approved);
    assert!(finished.finished_at.is_some());
    let output = finished.output.expect("output");
    assert!(!output.is_error);
    assert_eq!(output.content, "hello from the sandbox");
    assert_eq!(fx.tool_call_count(), 1);

    manager.shutdown().await;
}

#[tokio::test]
async fn denied_call_never_hits_server_and_returns_user_denied_error() {
    let fx = StdioFixture::new();
    let http = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager
        .upsert_server(http_config("http", &http.url(), BTreeMap::new()))
        .await;
    manager.connect("fs").await.unwrap();
    manager.connect("http").await.unwrap();

    // Deny over stdio
    let id_stdio = manager
        .request_approval(ToolCallRecord::pending(
            "fs",
            "read_file",
            json!({"path": "hello.txt"}),
        ))
        .unwrap();
    let h1 = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id_stdio, Duration::from_secs(5)).await }
    });
    manager.deny(id_stdio, "sensitive file").unwrap();
    let res1 = h1.await.unwrap().unwrap();
    assert_eq!(
        res1.approval,
        ToolApprovalState::Denied {
            reason: "sensitive file".into()
        }
    );
    let out1 = res1.output.expect("output");
    assert!(out1.is_error);
    assert_eq!(out1.content, "User denied this tool call: sensitive file");
    assert_eq!(fx.tool_call_count(), 0);

    // Deny over HTTP
    let id_http = manager
        .request_approval(ToolCallRecord::pending(
            "http",
            "fetch",
            json!({"url": "https://example.com"}),
        ))
        .unwrap();
    let h2 = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id_http, Duration::from_secs(5)).await }
    });
    manager.deny(id_http, "not allowed").unwrap();
    let res2 = h2.await.unwrap().unwrap();
    let out2 = res2.output.expect("output");
    assert!(out2.is_error);
    assert_eq!(out2.content, "User denied this tool call: not allowed");
    assert_eq!(http.state.tool_calls.load(Ordering::SeqCst), 0);

    manager.shutdown().await;
}

#[tokio::test]
async fn double_approve_approve_after_deny_and_unknown_ids_are_rejected() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    // Unknown tool call id
    assert!(matches!(
        manager.approve(ToolCallId::new()),
        Err(ApprovalError::UnknownToolCall(_))
    ));
    assert!(matches!(
        manager.deny(ToolCallId::new(), "no"),
        Err(ApprovalError::UnknownToolCall(_))
    ));

    // Double approve + deny after approve
    let id1 = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();
    manager.approve(id1).unwrap();
    assert_eq!(
        manager.approve(id1),
        Err(ApprovalError::AlreadyDecided(id1))
    );
    assert_eq!(
        manager.deny(id1, "too late"),
        Err(ApprovalError::AlreadyDecided(id1))
    );

    // Approve after deny + double deny
    let id2 = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();
    manager.deny(id2, "nope").unwrap();
    assert_eq!(
        manager.approve(id2),
        Err(ApprovalError::AlreadyDecided(id2))
    );
    assert_eq!(
        manager.deny(id2, "again"),
        Err(ApprovalError::AlreadyDecided(id2))
    );

    // Executing id1 once succeeds, and after completion id1 is removed so replay fails.
    let done = manager
        .await_and_execute(id1, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(!done.output.unwrap().is_error);
    assert_eq!(
        manager.approve(id1),
        Err(ApprovalError::UnknownToolCall(id1))
    );
    assert_eq!(
        manager.await_and_execute(id1, Duration::from_secs(5)).await,
        Err(ApprovalError::UnknownToolCall(id1))
    );
    assert_eq!(fx.tool_call_count(), 1);

    manager.shutdown().await;
}

#[tokio::test]
async fn unknown_tool_and_oversized_args_rejected_before_server_call() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    // Unknown tool rejected at request_approval time
    let err = manager
        .request_approval(ToolCallRecord::pending("fs", "rm_rf", json!({})))
        .unwrap_err();
    assert_eq!(
        err,
        ApprovalError::UnknownTool {
            server: "fs".into(),
            tool: "rm_rf".into()
        }
    );

    // Oversized args (> 256 KiB) rejected
    let huge = "a".repeat(MAX_ARGUMENT_BYTES + 16);
    let err = manager
        .request_approval(ToolCallRecord::pending("fs", "fetch", json!({"url": huge})))
        .unwrap_err();
    assert!(matches!(err, ApprovalError::ArgumentsTooLarge { .. }));

    // Disabled server rejected
    manager.set_enabled("fs", false).await.unwrap();
    let err = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap_err();
    assert_eq!(err, ApprovalError::ServerDisabled("fs".into()));

    assert_eq!(fx.tool_call_count(), 0);
}

#[tokio::test]
async fn oversized_output_is_truncated_cleanly_on_utf8_boundary() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    // Ask for ~700 KiB of 3-byte UTF-8 '€' characters (> 512 KiB cap).
    let id = manager
        .request_approval(ToolCallRecord::pending(
            "fs",
            "big_output",
            json!({"bytes": 700 * 1024}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let finished = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap();
    let out = finished.output.expect("output");
    assert!(!out.is_error);
    assert!(
        out.content.len() <= MAX_OUTPUT_BYTES,
        "output len {} > {}",
        out.content.len(),
        MAX_OUTPUT_BYTES
    );
    assert!(out.content.ends_with(TRUNCATION_MARKER));
    assert!(out.content.starts_with("€€€"));

    manager.shutdown().await;
}

#[tokio::test]
async fn timeout_sends_notifications_cancelled_and_returns_error_output() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let id = manager
        .request_approval(ToolCallRecord::pending("fs", "sleep", json!({"ms": 5000})))
        .unwrap();
    manager.approve(id).unwrap();
    let finished = manager
        .await_and_execute(id, Duration::from_millis(120))
        .await
        .unwrap();
    let out = finished.output.expect("output");
    assert!(out.is_error);
    assert!(out.content.contains("timed out"), "got: {}", out.content);

    // Server observed `notifications/cancelled` for the timeout and aborted its sleep.
    // A dropped in-flight call must not also emit reason "user cancelled".
    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("notification notifications/cancelled timeout")
                && fx.log_contains("sleep aborted after cancellation")
                && !fx.log_contains("notification notifications/cancelled user cancelled")
        })
        .await,
        "timeout cancellation not observed by server: {:?}",
        fx.log_lines()
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn dropping_in_flight_tool_call_notifies_server_and_records_cancelled_after_start() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let id = manager
        .request_approval(ToolCallRecord::pending("fs", "sleep", json!({"ms": 5000})))
        .unwrap();
    manager.approve(id).unwrap();

    let task = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(30)).await }
    });

    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("tools/call sleep")
        })
        .await,
        "tool call did not start: {:?}",
        fx.log_lines()
    );

    task.abort();
    let joined = task.await;
    assert!(
        joined
            .expect_err("in-flight call must be aborted")
            .is_cancelled(),
        "drop path did not abort the executing call"
    );

    assert!(
        manager.gate().get(id).is_none(),
        "in-flight call must leave the active gate"
    );
    let recorded = manager
        .take_cancelled_after_start(id)
        .expect("cancelled-after-start record");
    assert!(
        !matches!(recorded.approval, ToolApprovalState::Denied { .. }),
        "executed call was recorded as Denied: {:?}",
        recorded.approval
    );
    assert_eq!(
        recorded.approval,
        ToolApprovalState::Cancelled {
            reason: "user cancelled".into()
        }
    );
    let out = recorded.output.expect("output");
    assert!(out.is_error);
    assert_eq!(out.content, "cancelled after start; may have side effects");
    assert!(recorded.finished_at.is_some());
    assert!(manager.take_cancelled_after_start(id).is_none());

    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("notification notifications/cancelled user cancelled")
                && fx.log_contains("sleep aborted after cancellation")
                && !fx.log_contains("notification notifications/cancelled timeout")
        })
        .await,
        "user cancellation not observed by server: {:?}",
        fx.log_lines()
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn dropping_in_flight_http_tool_call_cancels_with_integer_request_id() {
    let fx = StdioFixture::new();
    let http = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = McpManager::new();
    manager
        .upsert_server(http_config("http", &http.url(), BTreeMap::new()))
        .await;
    manager.connect("http").await.unwrap();

    let id = manager
        .request_approval(ToolCallRecord::pending(
            "http",
            "sleep",
            json!({"ms": 5000}),
        ))
        .unwrap();
    manager.approve(id).unwrap();

    let task = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(30)).await }
    });

    assert!(
        eventually(Duration::from_secs(5), || {
            http.state.log_contains("tools/call sleep id=")
        })
        .await,
        "HTTP tools/call did not start: {:?}",
        http.state.log_lines()
    );
    let call_id = http
        .state
        .log_lines()
        .iter()
        .find_map(|line| {
            let rest = line.strip_prefix("tools/call sleep id=")?;
            serde_json::from_str::<serde_json::Value>(rest)
                .ok()
                .and_then(|value| value.as_u64())
        })
        .expect("tools/call id must be a JSON integer");

    task.abort();
    assert!(
        task.await
            .expect_err("in-flight HTTP call must be aborted")
            .is_cancelled()
    );

    assert!(
        eventually(Duration::from_secs(5), || {
            http.state.log_lines().iter().any(|line| {
                line.contains("notification notifications/cancelled")
                    && line.contains("\"reason\":\"user cancelled\"")
            })
        })
        .await,
        "HTTP cancellation not observed: {:?}",
        http.state.log_lines()
    );
    let params = http
        .state
        .log_lines()
        .iter()
        .find_map(|line| {
            let json_at = line.find('{')?;
            if !line.contains("notifications/cancelled") {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(&line[json_at..]).ok()
        })
        .expect("cancellation params");
    assert!(
        params
            .get("requestId")
            .is_some_and(serde_json::Value::is_number),
        "requestId must be a JSON number, got {params}"
    );
    assert_eq!(params["requestId"].as_u64(), Some(call_id));
    assert_eq!(params["reason"].as_str(), Some("user cancelled"));

    let recorded = manager
        .take_cancelled_after_start(id)
        .expect("cancelled-after-start record");
    assert_eq!(
        recorded.approval,
        ToolApprovalState::Cancelled {
            reason: "user cancelled".into()
        }
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn drop_during_fatal_close_records_cancelled_not_denied() {
    let fx = StdioFixture::new();
    let http = TestHttpServer::start(fx.root.clone(), None).await;
    let manager = McpManager::new();
    manager
        .upsert_server(http_config("http", &http.url(), BTreeMap::new()))
        .await;
    manager.connect("http").await.unwrap();

    let id = manager
        .request_approval(ToolCallRecord::pending("http", "unauthorized", json!({})))
        .unwrap();
    manager.approve(id).unwrap();

    let task = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(30)).await }
    });

    assert!(
        eventually(Duration::from_secs(5), || {
            http.state.log_contains("tools/call unauthorized")
                && http.state.log_contains("DELETE hang")
        })
        .await,
        "fatal close did not start: {:?}",
        http.state.log_lines()
    );

    task.abort();
    assert!(
        task.await
            .expect_err("drop during close must abort the call")
            .is_cancelled()
    );

    assert!(
        manager.gate().get(id).is_none(),
        "the call must leave the active gate"
    );
    let recorded = manager
        .take_cancelled_after_start(id)
        .expect("drop during close must stash Cancelled, not discard");
    assert!(
        !matches!(recorded.approval, ToolApprovalState::Denied { .. }),
        "executed call was recorded as Denied: {:?}",
        recorded.approval
    );
    assert_eq!(
        recorded.approval,
        ToolApprovalState::Cancelled {
            reason: "user cancelled".into()
        }
    );
    let out = recorded.output.expect("output");
    assert!(out.is_error);
    assert_eq!(out.content, "cancelled after start; may have side effects");

    manager.shutdown().await;
}

#[tokio::test]
async fn shutdown_clears_untaken_cancelled_after_start_records() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let id = manager
        .request_approval(ToolCallRecord::pending("fs", "sleep", json!({"ms": 5000})))
        .unwrap();
    manager.approve(id).unwrap();

    let task = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id, Duration::from_secs(30)).await }
    });
    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("tools/call sleep")
        })
        .await,
        "tool call did not start: {:?}",
        fx.log_lines()
    );
    task.abort();
    let _ = task.await;

    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("notification notifications/cancelled user cancelled")
        })
        .await,
        "cancellation was not recorded before shutdown: {:?}",
        fx.log_lines()
    );

    manager.shutdown().await;
    assert!(
        manager.take_cancelled_after_start(id).is_none(),
        "shutdown must drop untaken cancelled-after-start records"
    );
}

#[tokio::test]
async fn cancel_all_pending_denies_waiters_without_touching_server() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let id1 = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();
    let id2 = manager
        .request_approval(ToolCallRecord::pending(
            "fs",
            "fetch",
            json!({"url": "https://a"}),
        ))
        .unwrap();

    let h1 = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id1, Duration::from_secs(5)).await }
    });
    let h2 = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id2, Duration::from_secs(5)).await }
    });

    assert_eq!(manager.cancel_all_pending("generation stopped"), 2);
    for h in [h1, h2] {
        let rec = h.await.unwrap().unwrap();
        assert_eq!(
            rec.approval,
            ToolApprovalState::Denied {
                reason: "generation stopped".into()
            }
        );
        let out = rec.output.unwrap();
        assert!(out.is_error);
        assert_eq!(
            out.content,
            "User denied this tool call: generation stopped"
        );
    }
    assert_eq!(fx.tool_call_count(), 0);

    manager.shutdown().await;
}

#[tokio::test]
async fn filesystem_sandbox_lists_and_blocks_traversal() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let id_list = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();
    manager.approve(id_list).unwrap();
    let list_out = manager
        .await_and_execute(id_list, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(!list_out.is_error);
    assert_eq!(list_out.content, "hello.txt\nsub/");

    // Attempted traversal outside sandbox returns tool-level error (`isError: true`).
    let id_escape = manager
        .request_approval(ToolCallRecord::pending(
            "fs",
            "read_file",
            json!({"path": "../secret.txt"}),
        ))
        .unwrap();
    manager.approve(id_escape).unwrap();
    let escape_out = manager
        .await_and_execute(id_escape, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(escape_out.is_error);
    assert!(escape_out.content.contains("sandbox"));

    manager.shutdown().await;
}

#[tokio::test]
async fn cancel_pending_for_conversation_leaves_other_conversations_pending() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let conv_a = shale_core::ConversationId::new();
    let conv_b = shale_core::ConversationId::new();

    let id_a = manager
        .request_approval_for_conversation(
            conv_a,
            ToolCallRecord::pending("fs", "read_file", json!({"path": "hello.txt"})),
        )
        .unwrap();
    let id_b = manager
        .request_approval_for_conversation(
            conv_b,
            ToolCallRecord::pending("fs", "read_file", json!({"path": "hello.txt"})),
        )
        .unwrap();

    let h_a = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id_a, Duration::from_secs(5)).await }
    });
    let h_b = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id_b, Duration::from_secs(5)).await }
    });

    // Cancelling conversation A must deny only A and leave B pending.
    assert_eq!(
        manager.cancel_pending_for_conversation(conv_a, "generation stopped"),
        1
    );
    let rec_a = h_a.await.unwrap().unwrap();
    assert_eq!(
        rec_a.approval,
        ToolApprovalState::Denied {
            reason: "generation stopped".into()
        }
    );
    assert_eq!(fx.tool_call_count(), 0);
    assert!(
        !h_b.is_finished(),
        "conversation B must still be awaiting approval"
    );

    // Conversation B can still be approved and executed normally.
    manager.approve(id_b).unwrap();
    let rec_b = h_b.await.unwrap().unwrap();
    assert_eq!(rec_b.approval, ToolApprovalState::Approved);
    let out_b = rec_b.output.expect("output");
    assert!(!out_b.is_error);
    assert_eq!(out_b.content, "hello from the sandbox");
    assert_eq!(fx.tool_call_count(), 1);

    manager.shutdown().await;
}

#[tokio::test]
async fn builtin_tool_runs_only_after_approval_and_reserves_its_server_id() {
    let fx = StdioFixture::new();
    let spec = shale_core::McpToolSpec {
        server_id: "host_tools".into(),
        name: "lookup".into(),
        description: String::new(),
        input_schema: json!({ "type": "object" }),
        ..shale_core::McpToolSpec::default()
    };
    let definition = spec.approval_binding();
    let manager = McpManager::with_builtin_tools(vec![spec]);
    let runs = std::sync::atomic::AtomicUsize::new(0);
    let timeout = Duration::from_secs(5);
    let run = |id| {
        manager.await_and_execute_builtin(id, timeout, |record| {
            runs.fetch_add(1, Ordering::SeqCst);
            async move {
                shale_core::ToolCallOutput {
                    content: format!("ran {}", record.tool_name),
                    is_error: false,
                    structured_content: None,
                    parts: Vec::new(),
                }
            }
        })
    };
    let request = || {
        let record = ToolCallRecord::pending("host_tools", "lookup", json!({}));
        manager.request_approval(record).unwrap()
    };

    let pending = request();
    let waited = tokio::time::timeout(Duration::from_millis(50), run(pending)).await;
    assert!(waited.is_err(), "a pending call must keep waiting");
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    let denied = request();
    manager.deny(denied, "no").unwrap();
    let record = run(denied).await.unwrap();
    assert!(matches!(record.approval, ToolApprovalState::Denied { .. }));
    assert_eq!(runs.load(Ordering::SeqCst), 0);

    let approved = request();
    manager.approve_and_always_allow(approved).unwrap();
    let record = run(approved).await.unwrap();
    assert_eq!(record.output.unwrap().content, "ran lookup");
    assert!(manager.is_always_allowed("host_tools", "lookup"));

    // Withdrawn before it was sent: the call is asked about, not run.
    let withdrawn = request();
    manager.revoke_always_allow("host_tools", "lookup");
    assert!(matches!(
        run(withdrawn).await,
        Err(shale_mcp::ApprovalError::GrantWithdrawn(_))
    ));
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // A saved grant is restored without a server, but only for the same tool.
    let saved = manager
        .grant_always_allow("host_tools", "lookup", &definition)
        .unwrap();
    manager.revoke_always_allow("host_tools", "lookup");
    let restore = |approved: &serde_json::Value| {
        manager.restore_always_allow("host_tools", "lookup", |live| live == approved)
    };
    assert_eq!(restore(&saved), Ok(true));
    assert!(manager.is_always_allowed("host_tools", "lookup"));
    assert_eq!(restore(&json!({})), Ok(false));
    assert!(!manager.is_always_allowed("host_tools", "lookup"));

    // An MCP server must not be able to take over the reserved id.
    manager.upsert_server(fx.config("host_tools", &[])).await;
    let err = manager.connect("host_tools").await.unwrap_err();
    assert!(err.to_string().contains("reserved"), "{err}");
    assert!(manager.tools().is_empty());
}

#[tokio::test]
async fn approve_and_grant_always_allow_if_checks_definition_and_pending_state() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("srv", &[])).await;
    manager.connect("srv").await.expect("connect");

    let definition = manager
        .tools()
        .into_iter()
        .find(|t| t.name == "read_file")
        .expect("read_file tool")
        .approval_binding();

    let call_id = manager
        .request_approval(ToolCallRecord::pending(
            "srv",
            "read_file",
            json!({"path": "hello.txt"}),
        ))
        .expect("pending call");

    // Wrong definition leaves the call Pending and grants nothing.
    let err = manager
        .approve_and_grant_always_allow_if(call_id, &json!({"name": "wrong"}), |_, _| true)
        .unwrap_err();
    assert!(matches!(err, ApprovalError::DefinitionChanged { .. }));
    assert_eq!(
        manager.gate().get(call_id).unwrap().approval,
        ToolApprovalState::Pending
    );
    assert!(!manager.is_always_allowed("srv", "read_file"));

    // Returning false from should_grant approves the call without granting.
    let (record, granted) = manager
        .approve_and_grant_always_allow_if(call_id, &definition, |_, _| false)
        .expect("approve without grant");
    assert_eq!(record.approval, ToolApprovalState::Approved);
    assert!(!granted);
    assert!(!manager.is_always_allowed("srv", "read_file"));

    // An already-approved call is rejected without granting.
    let err = manager
        .approve_and_grant_always_allow_if(call_id, &definition, |_, _| true)
        .unwrap_err();
    assert!(matches!(err, ApprovalError::AlreadyDecided(_)));
    assert!(!manager.is_always_allowed("srv", "read_file"));

    // Matching definition + should_grant == true approves and grants atomically.
    let second_id = manager
        .request_approval(ToolCallRecord::pending(
            "srv",
            "read_file",
            json!({"path": "hello.txt"}),
        ))
        .expect("second pending call");
    let (record, granted) = manager
        .approve_and_grant_always_allow_if(second_id, &definition, |_, _| true)
        .expect("approve and grant");
    assert_eq!(record.approval, ToolApprovalState::Approved);
    assert!(granted);
    assert!(manager.is_always_allowed("srv", "read_file"));

    manager.shutdown().await;
}

#[tokio::test]
async fn concurrency_limit_only_applies_after_approval() {
    let spec = shale_core::McpToolSpec {
        server_id: "host_tools".into(),
        name: "work".into(),
        description: String::new(),
        input_schema: json!({ "type": "object" }),
        ..shale_core::McpToolSpec::default()
    };
    let manager = Arc::new(McpManager::with_builtin_tools(vec![spec]));
    let sem = Arc::new(tokio::sync::Semaphore::new(1));
    let timeout = Duration::from_secs(5);

    let pending_id = manager
        .request_approval(ToolCallRecord::pending("host_tools", "work", json!({})))
        .expect("pending call");
    let approved_id = manager
        .request_approval(ToolCallRecord::pending("host_tools", "work", json!({})))
        .expect("approved call");
    let third_id = manager
        .request_approval(ToolCallRecord::pending("host_tools", "work", json!({})))
        .expect("third call");

    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let spawn_call = |id| {
        let manager = Arc::clone(&manager);
        let sem = Arc::clone(&sem);
        let active = Arc::clone(&active);
        let peak = Arc::clone(&peak);
        tokio::spawn(async move {
            manager
                .await_and_execute_builtin_with_limit(id, timeout, &sem, |_rec| {
                    let active = Arc::clone(&active);
                    let peak = Arc::clone(&peak);
                    async move {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        shale_core::ToolCallOutput {
                            content: "ok".into(),
                            is_error: false,
                            structured_content: None,
                            parts: Vec::new(),
                        }
                    }
                })
                .await
        })
    };

    // Even with a limit of 1, the still-pending first call must not hold the slot
    // or block the approved second and third calls from running one at a time.
    let pending_task = spawn_call(pending_id);
    let second_task = spawn_call(approved_id);
    let third_task = spawn_call(third_id);
    tokio::task::yield_now().await;

    manager.approve(approved_id).unwrap();
    manager.approve(third_id).unwrap();
    assert_eq!(
        second_task.await.unwrap().unwrap().output.unwrap().content,
        "ok"
    );
    assert_eq!(
        third_task.await.unwrap().unwrap().output.unwrap().content,
        "ok"
    );
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "semaphore limit of 1 must serialize approved executions"
    );

    manager.deny(pending_id, "cancelled").unwrap();
    assert!(matches!(
        pending_task.await.unwrap().unwrap().approval,
        ToolApprovalState::Denied { .. }
    ));
}
