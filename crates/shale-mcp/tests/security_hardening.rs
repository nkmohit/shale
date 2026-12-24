//! Adversarial security & reliability hardening tests for `shale-mcp`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use serde_json::{Value, json};
use shale_core::{
    McpServerConfig, McpServerStatus, McpTransport, ToolApprovalState, ToolCallRecord,
};
use shale_mcp::http::HttpTransport;
use shale_mcp::jsonrpc;
use shale_mcp::stdio::StdioTransport;
use shale_mcp::{
    ApprovalError, ApprovalGate, ClientOptions, MAX_ARGUMENT_BYTES, MAX_ARGUMENT_DEPTH,
    MAX_BATCH_SIZE, MAX_CONSECUTIVE_FAILURES, MAX_JSON_DEPTH, MAX_MESSAGE_BYTES, McpClient,
    McpError, McpManager, TRANSPORT_EVENT_QUEUE_CAP, Transport, transport_event_channel,
};
use support::{StdioFixture, http_config};
use tokio::sync::Barrier;

fn nested_json_object(depth: usize) -> Value {
    let mut val = json!({ "leaf": 1 });
    for _ in 0..depth {
        let mut map = serde_json::Map::new();
        map.insert("a".to_owned(), val);
        val = Value::Object(map);
    }
    val
}

// ---------------------------------------------------------------------------
// 1. HTTP MCP URL, SSRF, userinfo, and header injection hardening
// ---------------------------------------------------------------------------

#[test]
fn http_mcp_rejects_ssrf_metadata_link_local_and_unspecified_ips() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();
    let blocked = [
        "http://169.254.169.254/mcp",
        "https://169.254.169.254/mcp",
        "https://169.254.42.1/mcp",
        "https://[fe80::1]/mcp",
        "https://[febf::dead:beef]/mcp",
        "http://0.0.0.0:8080/mcp",
        "https://0.0.0.0/mcp",
        "http://[::]:8080/mcp",
        "https://[::]/mcp",
        "https://[::ffff:169.254.169.254]/mcp",
        "https://[::ffff:0.0.0.0]/mcp",
        "https://metadata.google.internal/mcp",
        "https://metadata.goog/mcp",
        "https://metadata.aws.internal/mcp",
    ];
    for url in blocked {
        let err = HttpTransport::new(url, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected SSRF block for {url}"));
        assert!(
            matches!(err, McpError::InvalidConfig(_)),
            "unexpected error for {url}: {err:?}"
        );
    }

    // Loopback endpoints remain permitted for local MCP servers.
    for allowed in [
        "http://127.0.0.1:8080/mcp",
        "http://[::1]:8080/mcp",
        "http://localhost:8080/mcp",
        "https://mcp.example.com/v1",
    ] {
        assert!(
            HttpTransport::new(allowed, &none, tx.clone()).is_ok(),
            "expected allowed URL: {allowed}"
        );
    }
}

#[test]
fn http_mcp_rejects_userinfo_credentials_and_url_control_chars() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();
    let canary = "CANARY_URL_SECRET_7766";
    let bad_urls = [
        format!("https://user:{canary}@example.com/mcp"),
        format!("https://{canary}@example.com/mcp"),
        "https://@example.com/mcp".to_owned(),
        "https://:@example.com/mcp".to_owned(),
        "https://example.com/mcp\r\nX-Injected: 1".to_owned(),
        "https://example.com/mcp\0".to_owned(),
    ];
    for url in &bad_urls {
        let err = HttpTransport::new(url, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected rejection for {url:?}"));
        assert!(matches!(err, McpError::InvalidConfig(_)));
        assert!(!err.to_string().contains(canary));
    }
}

#[test]
fn http_mcp_rejects_crlf_and_control_char_header_injection() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let canary = "CANARY_HEADER_VALUE_5544";
    let bad_cases = [
        ("X-Bad\r\nName".to_owned(), "ok".to_owned()),
        ("X-Bad\nName".to_owned(), "ok".to_owned()),
        ("X-Bad\0Name".to_owned(), "ok".to_owned()),
        (String::new(), "ok".to_owned()),
        (
            "Authorization".to_owned(),
            format!("Bearer {canary}\r\nX-Evil: injected"),
        ),
        ("X-Token".to_owned(), format!("{canary}\nX-Evil: 1")),
        ("X-Token".to_owned(), format!("{canary}\r")),
        ("X-Token".to_owned(), format!("{canary}\0")),
    ];
    for (name, val) in bad_cases {
        let headers = BTreeMap::from([(name.clone(), val)]);
        let err = HttpTransport::new("https://example.com/mcp", &headers, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected header rejection for `{name}`"));
        assert!(matches!(err, McpError::InvalidConfig(_)));
        assert!(
            !err.to_string().contains(canary),
            "header secret leaked in error: {err}"
        );
    }
}

#[tokio::test]
async fn http_mcp_scrubs_auth_header_echoed_in_error_body() {
    let canary = "CANARY_MCP_AUTH_TOKEN_332211";
    let app = Router::new().route(
        "/mcp",
        post(|headers: HeaderMap| async move {
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("server crashed while verifying {auth}"),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let headers = BTreeMap::from([("Authorization".to_owned(), format!("Bearer {canary}"))]);
    let cfg = http_config("echo-err", &format!("http://{addr}/mcp"), headers);
    let err = McpClient::connect(&cfg, ClientOptions::default())
        .await
        .expect_err("expected 500 error");
    assert!(
        !err.to_string().contains(canary),
        "auth token leaked in Display: {err}"
    );
    assert!(
        !format!("{err:?}").contains(canary),
        "auth token leaked in Debug: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Stdio malformed binary / invalid UTF-8 / oversized noise resilience
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_survives_malformed_binary_invalid_utf8_and_oversized_stdout_noise() {
    // Spawn a minimal POSIX shell MCP server that emits raw invalid UTF-8 bytes,
    // truncated JSON, and valid JSON-RPC frames interleaved.
    let script = r#"
printf '\377\376\200\360\237not-utf8-banner\n'
printf '{"broken json without closing brace\n'
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '\377\200noise-before-init\n'
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"noisy-server","version":"1.0"}}}\n'
      ;;
    *'"tools/list"'*)
      printf '\360\237\222broken-emoji-line\n'
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo tool","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}}}}]}}\n'
      ;;
    *'"tools/call"'*)
      printf '\377\377\377binary-noise\n'
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"survived-binary-noise"}]}}\n'
      ;;
  esac
done
"#;

    let config = McpServerConfig {
        id: "noisy".into(),
        name: "Noisy Stdio".into(),
        transport: McpTransport::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    let manager = McpManager::new();
    manager.upsert_server(config).await;
    manager
        .connect("noisy")
        .await
        .expect("must connect cleanly despite binary/invalid UTF-8 stdout noise");

    let id = manager
        .request_approval(ToolCallRecord::pending(
            "noisy",
            "echo",
            json!({"msg": "hi"}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let done = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap();
    let out = done.output.expect("output");
    assert!(!out.is_error);
    assert_eq!(out.content, "survived-binary-noise");

    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 3. JSON-RPC nesting depth, batch cap, and ApprovalGate depth/size bounds
// ---------------------------------------------------------------------------

#[test]
fn jsonrpc_enforces_nesting_depth_batch_size_and_byte_limits() {
    // Deeply nested JSON-RPC message (> MAX_JSON_DEPTH = 64) rejected without stack overflow.
    let deep_val = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": nested_json_object(MAX_JSON_DEPTH + 5),
    });
    let deep_bytes = serde_json::to_vec(&deep_val).unwrap();
    let err = jsonrpc::parse_payload(&deep_bytes).expect_err("deep json-rpc must be rejected");
    assert!(
        matches!(err, McpError::Protocol(ref m) if m.contains("nesting depth")),
        "got {err:?}"
    );

    // Oversized batch (> MAX_BATCH_SIZE = 128) rejected.
    let batch: Vec<Value> = (0..=MAX_BATCH_SIZE)
        .map(|i| json!({"jsonrpc": "2.0", "method": "notifications/tick", "params": {"i": i}}))
        .collect();
    let batch_bytes = serde_json::to_vec(&batch).unwrap();
    let err = jsonrpc::parse_payload(&batch_bytes).expect_err("huge batch must be rejected");
    assert!(
        matches!(err, McpError::Protocol(ref m) if m.contains("batch exceeds")),
        "got {err:?}"
    );

    // Oversized raw payload (> MAX_MESSAGE_BYTES) rejected before parsing.
    let huge = vec![b' '; MAX_MESSAGE_BYTES + 1];
    assert!(matches!(
        jsonrpc::parse_payload(&huge),
        Err(McpError::ResponseTooLarge(_))
    ));
}

#[test]
fn approval_gate_rejects_deeply_nested_and_oversized_arguments() {
    let gate = ApprovalGate::new();

    // Depth 200 (far above MAX_ARGUMENT_DEPTH = 32) rejected iteratively without stack overflow.
    let deep_rec = ToolCallRecord::pending("srv", "tool", nested_json_object(200));
    assert_eq!(
        gate.register(deep_rec),
        Err(ApprovalError::ArgumentsTooDeep {
            max_depth: MAX_ARGUMENT_DEPTH,
        })
    );

    // Exactly within depth limit succeeds.
    let ok_rec = ToolCallRecord::pending("srv", "tool", nested_json_object(MAX_ARGUMENT_DEPTH - 2));
    assert!(gate.register(ok_rec).is_ok());

    // Oversized args (> MAX_ARGUMENT_BYTES) rejected.
    let big_rec = ToolCallRecord::pending(
        "srv",
        "tool",
        json!({ "payload": "z".repeat(MAX_ARGUMENT_BYTES + 1) }),
    );
    assert!(matches!(
        gate.register(big_rec),
        Err(ApprovalError::ArgumentsTooLarge { .. })
    ));
}

// ---------------------------------------------------------------------------
// 4. Approval gate concurrency stress, cancel-all, and readOnlyHint bypass check
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_gate_concurrent_approve_deny_race_at_most_one_wins_never_executes_twice() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let mut total_approved = 0usize;
    let rounds = 15;
    let racers = 16;

    for _ in 0..rounds {
        let id = manager
            .request_approval(ToolCallRecord::pending(
                "fs",
                "read_file",
                json!({"path": "hello.txt"}),
            ))
            .unwrap();

        let barrier = Arc::new(Barrier::new(racers + 2));
        let approve_wins = Arc::new(AtomicUsize::new(0));
        let deny_wins = Arc::new(AtomicUsize::new(0));

        // Spawn two competing await_and_execute waiters: at most ONE may take the receiver.
        let exec1 = tokio::spawn({
            let m = manager.clone();
            let b = Arc::clone(&barrier);
            async move {
                b.wait().await;
                m.await_and_execute(id, Duration::from_secs(5)).await
            }
        });
        let exec2 = tokio::spawn({
            let m = manager.clone();
            let b = Arc::clone(&barrier);
            async move {
                b.wait().await;
                m.await_and_execute(id, Duration::from_secs(5)).await
            }
        });

        // Spawn racers alternating approve() and deny() simultaneously.
        let mut handles = Vec::with_capacity(racers);
        for i in 0..racers {
            let m = manager.clone();
            let b = Arc::clone(&barrier);
            let aw = Arc::clone(&approve_wins);
            let dw = Arc::clone(&deny_wins);
            handles.push(tokio::spawn(async move {
                b.wait().await;
                if i % 2 == 0 {
                    if m.approve(id).is_ok() {
                        aw.fetch_add(1, Ordering::SeqCst);
                    }
                } else if m.deny(id, "raced-deny").is_ok() {
                    dw.fetch_add(1, Ordering::SeqCst);
                }
            }));
        }

        for h in handles {
            h.await.unwrap();
        }
        let r1 = exec1.await.unwrap();
        let r2 = exec2.await.unwrap();

        let aw = approve_wins.load(Ordering::SeqCst);
        let dw = deny_wins.load(Ordering::SeqCst);
        assert_eq!(
            aw + dw,
            1,
            "exactly one decision must win (aw={aw}, dw={dw})"
        );

        // Exactly one await_and_execute succeeds; the second must get AlreadyAwaited or UnknownToolCall.
        let (ok_rec, err_res) = match (r1, r2) {
            (Ok(rec), Err(e)) | (Err(e), Ok(rec)) => (rec, e),
            other => panic!("expected exactly one waiter to succeed, got {other:?}"),
        };
        assert!(matches!(
            err_res,
            ApprovalError::AlreadyAwaited(_) | ApprovalError::UnknownToolCall(_)
        ));
        if aw == 1 {
            assert_eq!(ok_rec.approval, ToolApprovalState::Approved);
            assert!(!ok_rec.output.unwrap().is_error);
            total_approved += 1;
        } else {
            assert!(matches!(ok_rec.approval, ToolApprovalState::Denied { .. }));
            assert!(ok_rec.output.unwrap().is_error);
        }
    }

    assert_eq!(
        fx.tool_call_count(),
        total_approved,
        "server must execute exactly once per approved call and never twice"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn approval_gate_cancel_all_pending_immediately_rejects_many_waiters() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    let count = 20;
    let mut waiters = Vec::with_capacity(count);
    for _ in 0..count {
        let id = manager
            .request_approval(ToolCallRecord::pending(
                "fs",
                "read_file",
                json!({"path": "hello.txt"}),
            ))
            .unwrap();
        let m = manager.clone();
        waiters.push(tokio::spawn(async move {
            m.await_and_execute(id, Duration::from_secs(5)).await
        }));
    }

    let cancelled = manager.cancel_all_pending("user aborted turn");
    assert_eq!(cancelled, count);

    for w in waiters {
        let rec = tokio::time::timeout(Duration::from_secs(2), w)
            .await
            .expect("waiter must resolve immediately")
            .unwrap()
            .unwrap();
        assert_eq!(
            rec.approval,
            ToolApprovalState::Denied {
                reason: "user aborted turn".into()
            }
        );
        let out = rec.output.unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("user aborted turn"));
    }
    assert_eq!(fx.tool_call_count(), 0);
    manager.shutdown().await;
}

#[tokio::test]
async fn readonly_hint_annotations_never_bypass_approval_even_when_sibling_approved() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();

    // `read_file` advertises `readOnlyHint: true` and `destructiveHint: false`.
    let id_ro = manager
        .request_approval(ToolCallRecord::pending(
            "fs",
            "read_file",
            json!({"path": "hello.txt"}),
        ))
        .unwrap();
    let id_sibling = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();

    let ro_waiter = tokio::spawn({
        let m = manager.clone();
        async move { m.await_and_execute(id_ro, Duration::from_secs(5)).await }
    });

    // Approving and running the sibling must NOT affect or auto-approve `read_file`.
    manager.approve(id_sibling).unwrap();
    let sib_done = manager
        .await_and_execute(id_sibling, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(!sib_done.output.unwrap().is_error);
    assert_eq!(fx.tool_call_count(), 1);
    assert!(!ro_waiter.is_finished());
    assert_eq!(
        manager.gate().get(id_ro).unwrap().approval,
        ToolApprovalState::Pending
    );

    manager.deny(id_ro, "explicitly denied").unwrap();
    let ro_done = ro_waiter.await.unwrap().unwrap();
    assert!(ro_done.output.unwrap().is_error);
    assert_eq!(fx.tool_call_count(), 1);
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 5. Per-server failure counter & disconnect-on-fatal-error circuit breaker
// ---------------------------------------------------------------------------

#[tokio::test]
async fn manager_tracks_consecutive_failures_and_trips_circuit_breaker() {
    let fx = StdioFixture::new();
    let manager = McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    manager.connect("fs").await.unwrap();
    assert_eq!(manager.consecutive_failures("fs"), 0);

    // 1. Trigger a timeout failure -> counter becomes 1, server stays connected.
    let id_to = manager
        .request_approval(ToolCallRecord::pending("fs", "sleep", json!({"ms": 2000})))
        .unwrap();
    manager.approve(id_to).unwrap();
    let _ = manager
        .await_and_execute(id_to, Duration::from_millis(40))
        .await
        .unwrap();
    assert_eq!(manager.consecutive_failures("fs"), 1);
    assert!(matches!(
        manager.status("fs"),
        Some(McpServerStatus::Connected { .. })
    ));

    // 2. A healthy tool call resets consecutive_failures back to 0.
    let id_ok = manager
        .request_approval(ToolCallRecord::pending("fs", "list_dir", json!({})))
        .unwrap();
    manager.approve(id_ok).unwrap();
    let ok = manager
        .await_and_execute(id_ok, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(!ok.output.unwrap().is_error);
    assert_eq!(manager.consecutive_failures("fs"), 0);

    // 3. MAX_CONSECUTIVE_FAILURES consecutive timeouts trip the circuit breaker and disconnect.
    for expected in 1..=MAX_CONSECUTIVE_FAILURES {
        let id = manager
            .request_approval(ToolCallRecord::pending("fs", "sleep", json!({"ms": 2000})))
            .unwrap();
        manager.approve(id).unwrap();
        let res = manager
            .await_and_execute(id, Duration::from_millis(30))
            .await
            .unwrap();
        assert!(res.output.unwrap().is_error);
        assert_eq!(manager.consecutive_failures("fs"), expected);
    }

    assert!(
        matches!(
            manager.status("fs"),
            Some(McpServerStatus::Error(ref m)) if m.contains("consecutive failures")
        ),
        "expected circuit-breaker Error status, got {:?}",
        manager.status("fs")
    );
    // Subsequent request_approval must fail with ServerNotConnected.
    assert_eq!(
        manager.request_approval(ToolCallRecord::pending("fs", "list_dir", json!({}))),
        Err(ApprovalError::ServerNotConnected("fs".into()))
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn manager_disconnects_immediately_on_fatal_transport_error() {
    // A stdio server that completes handshake + tools/list, then crashes on tools/call.
    let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"crashy","version":"1.0"}}}\n'
      ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"boom","description":"Crashes server","inputSchema":{"type":"object","properties":{}}}]}}\n'
      ;;
    *'"tools/call"'*)
      exit 1
      ;;
  esac
done
"#;
    let config = McpServerConfig {
        id: "crashy".into(),
        name: "Crashy".into(),
        transport: McpTransport::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    let manager = McpManager::new();
    manager.upsert_server(config).await;
    manager.connect("crashy").await.unwrap();

    // Register two calls: one will trigger the fatal crash, the other stays pending.
    let id_crash = manager
        .request_approval(ToolCallRecord::pending("crashy", "boom", json!({})))
        .unwrap();
    let id_pending = manager
        .request_approval(ToolCallRecord::pending("crashy", "boom", json!({})))
        .unwrap();

    let pending_waiter = tokio::spawn({
        let m = manager.clone();
        async move {
            m.await_and_execute(id_pending, Duration::from_secs(5))
                .await
        }
    });

    manager.approve(id_crash).unwrap();
    let crashed = manager
        .await_and_execute(id_crash, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(crashed.output.unwrap().is_error);
    assert_eq!(manager.consecutive_failures("crashy"), 1);
    assert!(matches!(
        manager.status("crashy"),
        Some(McpServerStatus::Error(_))
    ));

    // Pending sibling call on the dead server is automatically denied!
    let sibling = tokio::time::timeout(Duration::from_secs(2), pending_waiter)
        .await
        .expect("pending call must be cancelled on fatal disconnect")
        .unwrap()
        .unwrap();
    assert!(matches!(sibling.approval, ToolApprovalState::Denied { .. }));

    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 6. Debug redaction audit across all MCP structs and errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn debug_redaction_audit_across_all_mcp_structs_and_errors() {
    let canary_env = "CANARY_MCP_ENV_SECRET_445566";
    let canary_header = "CANARY_MCP_AUTH_HEADER_778899";
    let canary_query = "CANARY_MCP_QUERY_TOKEN_112233";

    let stdio_cfg = McpServerConfig {
        id: "stdio-secret".into(),
        name: "Stdio Secret".into(),
        transport: McpTransport::Stdio {
            command: "true".into(),
            args: vec![],
            env: BTreeMap::from([("SECRET_TOKEN".to_owned(), canary_env.to_owned())]),
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    let http_cfg = McpServerConfig {
        id: "http-secret".into(),
        name: "HTTP Secret".into(),
        transport: McpTransport::Http {
            url: format!("https://mcp.example.com/v1?api_key={canary_query}"),
            headers: BTreeMap::from([(
                "Authorization".to_owned(),
                format!("Bearer {canary_header}"),
            )]),
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let http_transport = HttpTransport::new(
        &format!("https://mcp.example.com/v1?api_key={canary_query}"),
        &BTreeMap::from([(
            "Authorization".to_owned(),
            format!("Bearer {canary_header}"),
        )]),
        tx.clone(),
    )
    .unwrap();

    let stdio_transport = StdioTransport::spawn(
        "sh",
        &["-c".to_owned(), "sleep 5".to_owned()],
        &BTreeMap::from([("SECRET_TOKEN".to_owned(), canary_env.to_owned())]),
        tx,
    )
    .unwrap();

    let fx = StdioFixture::new();
    let live_cfg = fx.config_with_env(
        "live-secret",
        &[],
        BTreeMap::from([("SECRET_TOKEN".to_owned(), canary_env.to_owned())]),
    );
    let client = McpClient::connect(&live_cfg, ClientOptions::default())
        .await
        .unwrap();

    let manager = McpManager::new();
    manager.upsert_server(stdio_cfg.clone()).await;
    manager.upsert_server(http_cfg.clone()).await;
    manager.upsert_server(live_cfg.clone()).await;

    let gate = ApprovalGate::new();

    let outputs = [
        ("stdio_cfg", format!("{stdio_cfg:?}")),
        ("http_cfg", format!("{http_cfg:?}")),
        ("http_transport", format!("{http_transport:?}")),
        ("stdio_transport", format!("{stdio_transport:?}")),
        ("mcp_client", format!("{client:?}")),
        ("mcp_manager", format!("{manager:?}")),
        ("approval_gate", format!("{gate:?}")),
    ];

    for (label, text) in &outputs {
        assert!(
            !text.contains(canary_env),
            "{label} Debug leaked env secret: {text}"
        );
        assert!(
            !text.contains(canary_header),
            "{label} Debug leaked header secret: {text}"
        );
        if *label != "http_cfg" {
            // `HttpTransport` specifically redacts URL query strings too.
            assert!(
                !text.contains(canary_query),
                "{label} Debug leaked query token: {text}"
            );
        }
    }

    stdio_transport.shutdown().await;
    client.close().await;
    manager.shutdown().await;
}
