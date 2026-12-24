use super::*;

#[cfg(target_os = "linux")]
fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.trim_start().chars().next()
}

// ---------------------------------------------------------------------------
// 1. Issue #52: Stdio deadlock prevention & shutdown() responsiveness
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_server_request_burst_without_stdin_reads_does_not_deadlock_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let pid_path = pid_file.to_string_lossy().into_owned();

    // Child records its PID, blasts two 128-item batches of JSON-RPC `ping`
    // requests (far exceeding the 64-slot channel) without ever reading stdin,
    // and then sleeps.
    let script = format!(
        r#"
echo $$ > '{pid_path}'
batch="["
i=1
while [ "$i" -le 128 ]; do
  if [ "$i" -gt 1 ]; then batch="$batch,"; fi
  batch="$batch{{\"jsonrpc\":\"2.0\",\"id\":\"p-$i\",\"method\":\"ping\"}}"
  i=$((i + 1))
done
batch="$batch]"
printf '%s\n' "$batch"
printf '%s\n' "$batch"
exec sleep 60
"#
    );

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

    // Wait shortly so the child emits the burst into stdout and fills queues.
    assert!(
        eventually(Duration::from_secs(2), || pid_file.exists()).await,
        "child did not start"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;

    let started = Instant::now();
    let max_shutdown = shale_mcp::stdio::SHUTDOWN_GRACE + Duration::from_secs(2);
    tokio::time::timeout(max_shutdown, transport.shutdown())
        .await
        .expect("StdioTransport::shutdown() deadlocked on server-request burst");
    assert!(
        started.elapsed() < max_shutdown,
        "shutdown took too long: {:?}",
        started.elapsed()
    );

    #[cfg(target_os = "linux")]
    {
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            eventually(Duration::from_secs(2), || proc_state(pid).is_none()).await,
            "child process {pid} still present after shutdown (state={:?})",
            proc_state(pid)
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Issue #52: Prompt zombie reaping on unexpected exit & drop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_reaps_unexpectedly_exited_child_without_zombie() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("crash.pid");
    let pid_path = pid_file.to_string_lossy().into_owned();

    let script = format!("echo $$ > '{pid_path}'; exit 1");
    let (tx, mut rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

    // Wait for Closed event while STILL holding `transport` alive (no shutdown/drop).
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = rx.recv().await {
            if matches!(ev, TransportEvent::Closed(_)) {
                return true;
            }
        }
        false
    })
    .await
    .expect("timed out waiting for Closed event");
    assert!(closed);

    #[cfg(target_os = "linux")]
    {
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Because `reader_task` reaps on EOF, the exited child must not be a
        // `<defunct>` zombie ('Z') even while `transport` is still alive.
        assert!(
            eventually(Duration::from_secs(2), || {
                !matches!(proc_state(pid), Some('Z')) && proc_state(pid).is_none()
            })
            .await,
            "child {pid} left as zombie while transport is alive (state={:?})",
            proc_state(pid)
        );
    }

    // Keep transport alive until after the zombie check above.
    drop(transport);
}

#[tokio::test]
async fn stdio_drop_without_shutdown_kills_and_reaps_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("drop.pid");
    let pid_path = pid_file.to_string_lossy().into_owned();

    let script = format!("echo $$ > '{pid_path}'; exec sleep 60");
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

    assert!(
        // Starting a shell can take several seconds on a busy Windows machine.
        eventually(Duration::from_secs(10), || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .is_some_and(|s| !s.trim().is_empty())
        })
        .await,
        "child did not record pid"
    );

    // Drop without calling shutdown().
    drop(transport);

    #[cfg(target_os = "linux")]
    {
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            eventually(Duration::from_secs(2), || proc_state(pid).is_none()).await,
            "dropped child {pid} was not killed/reaped (state={:?})",
            proc_state(pid)
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Issue #52: Stdio stderr secret scrubbing from config_env
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_scrubs_config_env_secrets_from_stderr_diagnostics_and_errors() {
    let canary_api = "CANARY_STDIO_SECRET_TOKEN_987654";
    let canary_bearer = "CANARY_STDIO_BEARER_123456";
    let script = r#"
echo "fatal: failed connecting with token=$MY_SECRET_KEY auth=$AUTH_TOKEN" >&2
exit 1
"#;

    let env = BTreeMap::from([
        ("MY_SECRET_KEY".to_owned(), canary_api.to_owned()),
        ("AUTH_TOKEN".to_owned(), format!("Bearer {canary_bearer}")),
    ]);
    let config = McpServerConfig {
        id: "leaky-stdio".into(),
        name: "Leaky Stdio".into(),
        transport: McpTransport::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script.into()],
            env,
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    // 1. Direct McpClient::connect failure must scrub secrets from Display and Debug.
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect_err("expected connect failure");
    let display = err.to_string();
    let debug = format!("{err:?}");
    for canary in [canary_api, canary_bearer] {
        assert!(
            !display.contains(canary),
            "secret leaked in Display: {display}"
        );
        assert!(!debug.contains(canary), "secret leaked in Debug: {debug}");
    }
    assert!(
        display.contains("[REDACTED]"),
        "expected [REDACTED] marker in error: {display}"
    );

    // 2. Through McpManager, status() and diagnostics() must also never leak secrets.
    let manager = McpManager::new();
    manager.upsert_server(config).await;
    let mgr_err = manager
        .connect("leaky-stdio")
        .await
        .expect_err("expected manager connect failure");
    for canary in [canary_api, canary_bearer] {
        assert!(!mgr_err.to_string().contains(canary));
        assert!(!format!("{mgr_err:?}").contains(canary));
    }
    if let Some(McpServerStatus::Error(msg)) = manager.status("leaky-stdio") {
        for canary in [canary_api, canary_bearer] {
            assert!(!msg.contains(canary), "secret leaked in status: {msg}");
        }
    }
    for line in manager.diagnostics("leaky-stdio") {
        for canary in [canary_api, canary_bearer] {
            assert!(
                !line.contains(canary),
                "secret leaked in diagnostics: {line}"
            );
        }
    }
    manager.shutdown().await;
}

// ---------------------------------------------------------------------------
// 4. Issue #52: Oversized stdout response fails immediately & recovers framing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stdio_oversized_stdout_response_fails_immediately_and_recovers() {
    // Minimal shell server using python3 (available on Linux) or awk to emit a
    // > 4 MiB line for `huge` and a normal response for `small`.
    let script = format!(
        r#"
python3 -u -c '
import sys, json
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        resp = {{"jsonrpc":"2.0","id":mid,"result":{{"protocolVersion":"2025-03-26","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"big","version":"1"}}}}}}
        print(json.dumps(resp), flush=True)
    elif method == "tools/list":
        resp = {{"jsonrpc":"2.0","id":mid,"result":{{"tools":[
            {{"name":"huge","description":"Oversized","inputSchema":{{"type":"object","properties":{{}}}}}},
            {{"name":"small","description":"Normal","inputSchema":{{"type":"object","properties":{{}}}}}}
        ]}}}}
        print(json.dumps(resp), flush=True)
    elif method == "tools/call":
        name = msg["params"]["name"]
        if name == "huge":
            payload = "A" * ({limit} + 2048)
            print("{{\"jsonrpc\":\"2.0\",\"id\":" + str(mid) + ",\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"" + payload + "\"}}]}}}}", flush=True)
        else:
            resp = {{"jsonrpc":"2.0","id":mid,"result":{{"content":[{{"type":"text","text":"recovered-ok"}}]}}}}
            print(json.dumps(resp), flush=True)
'
"#,
        limit = MAX_MESSAGE_BYTES
    );

    let config = McpServerConfig {
        id: "oversized-stdio".into(),
        name: "Oversized Stdio".into(),
        transport: McpTransport::Stdio {
            command: "sh".into(),
            args: vec!["-c".into(), script],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    };

    let manager = McpManager::new();
    manager.upsert_server(config).await;
    manager.connect("oversized-stdio").await.unwrap();

    // Call `huge` with a long 30s timeout: must return an error immediately (<5s),
    // NOT hang waiting for the 30s timeout.
    let id_huge = manager
        .request_approval(ToolCallRecord::pending(
            "oversized-stdio",
            "huge",
            json!({}),
        ))
        .unwrap();
    manager.approve(id_huge).unwrap();
    let huge_done = tokio::time::timeout(
        Duration::from_secs(5),
        manager.await_and_execute(id_huge, Duration::from_secs(30)),
    )
    .await
    .expect("oversized stdout response hung instead of failing immediately")
    .unwrap();
    let out = huge_done.output.expect("error output");
    assert!(out.is_error);
    assert!(
        out.content.contains("limit") || out.content.contains("exceeds"),
        "expected size-limit error, got: {}",
        out.content
    );

    // Subsequent call on the same connection must still work (framing recovered).
    let id_small = manager
        .request_approval(ToolCallRecord::pending(
            "oversized-stdio",
            "small",
            json!({}),
        ))
        .unwrap();
    manager.approve(id_small).unwrap();
    let small_done = manager
        .await_and_execute(id_small, Duration::from_secs(5))
        .await
        .unwrap();
    let small_out = small_done.output.expect("small output");
    assert!(!small_out.is_error);
    assert_eq!(small_out.content, "recovered-ok");

    manager.shutdown().await;
}
