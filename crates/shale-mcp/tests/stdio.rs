#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::json;
use shale_core::McpServerStatus;
use shale_mcp::{ClientOptions, McpClient, McpError};
use support::{StdioFixture, eventually, tools};

#[tokio::test]
async fn handshake_skips_banner_paginates_and_answers_server_requests() {
    let fx = StdioFixture::new();
    let config = fx.config("ref", &["--page-size", "2"]);
    let client = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect("connect despite non-JSON startup banner");

    assert_eq!(client.protocol_version().as_deref(), Some("2025-03-26"));
    assert_eq!(client.server_name().as_deref(), Some("shale-reference"));
    // Page size 2 forces several `tools/list` round trips.
    let names: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names.len(), tools::tool_specs().len());
    assert!(names.contains(&"read_file".to_owned()));
    assert!(client.tools().iter().all(|t| t.server_id == "ref"));

    // The server sent `ping` and an unsupported `roots/list` request.
    assert!(
        eventually(Duration::from_secs(5), || {
            fx.log_contains("response srv-ping-1 ok") && fx.log_contains("response 99 error -32601")
        })
        .await,
        "server requests were not answered: {:?}",
        fx.log_lines()
    );
    // stderr is drained into the diagnostics ring.
    assert!(
        eventually(Duration::from_secs(5), || client
            .diagnostics()
            .iter()
            .any(|l| l.contains("ready on stdio")))
        .await
    );
    client.close().await;
    assert!(client.closed_reason().is_some());
}

#[tokio::test]
async fn string_echoed_response_ids_are_matched() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager
        .upsert_server(fx.config("ref", &["--string-ids"]))
        .await;
    manager.connect("ref").await.unwrap();
    let id = manager
        .request_approval(shale_core::ToolCallRecord::pending(
            "ref",
            "fetch",
            json!({"url": "http://x"}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let out = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert_eq!(out.content, "echo: http://x");
    manager.shutdown().await;
}

#[tokio::test]
async fn tools_list_changed_triggers_refresh() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(fx.config("ref", &[])).await;
    manager.connect("ref").await.unwrap();
    assert!(!manager.tools().iter().any(|t| t.name == "extra_tool"));
    let id = manager
        .request_approval(shale_core::ToolCallRecord::pending(
            "ref",
            "add_tool",
            json!({}),
        ))
        .unwrap();
    manager.approve(id).unwrap();
    let out = manager
        .await_and_execute(id, Duration::from_secs(5))
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(!out.is_error);
    assert!(
        eventually(Duration::from_secs(5), || manager
            .tools()
            .iter()
            .any(|t| t.name == "extra_tool"))
        .await,
        "tool list was not refreshed"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn missing_command_and_early_exit_fail_cleanly() {
    let fx = StdioFixture::new();
    let mut config = fx.config("ref", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "definitely-not-a-real-binary-xyz".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect_err("must fail");
    assert!(err.to_string().contains("command not found"), "{err}");

    config.transport = shale_core::McpTransport::Stdio {
        command: "true".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    assert!(
        McpClient::connect(&config, ClientOptions::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unsupported_protocol_version_is_rejected() {
    // A server that answers `initialize` with a version we do not speak.
    let fx = StdioFixture::new();
    let script = r#"read line; printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"1999-01-01","capabilities":{}}}\n'; sleep 1"#;
    let mut config = fx.config("old", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: BTreeMap::new(),
    };
    let err = McpClient::connect(&config, ClientOptions::default())
        .await
        .expect_err("must fail");
    assert!(matches!(err, McpError::UnsupportedVersion(v) if v == "1999-01-01"));
}

#[tokio::test]
async fn manager_reports_status_and_disconnects() {
    let fx = StdioFixture::new();
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(fx.config("fs", &[])).await;
    assert_eq!(manager.status("fs"), Some(McpServerStatus::Disconnected));
    manager.connect("fs").await.unwrap();
    assert_eq!(
        manager.status("fs"),
        Some(McpServerStatus::Connected {
            tool_count: tools::tool_specs().len()
        })
    );
    assert_eq!(manager.tools().len(), tools::tool_specs().len());

    manager.set_enabled("fs", false).await.unwrap();
    assert_eq!(manager.status("fs"), Some(McpServerStatus::Disconnected));
    assert!(manager.tools().is_empty());
    assert!(
        manager.connect("fs").await.is_err(),
        "disabled server must not connect"
    );

    manager.set_enabled("fs", true).await.unwrap();
    manager.connect("fs").await.unwrap();
    manager.remove_server("fs").await;
    assert!(manager.servers().is_empty());
}

#[tokio::test]
async fn failed_connection_surfaces_error_status() {
    let fx = StdioFixture::new();
    let mut config = fx.config("bad", &[]);
    config.transport = shale_core::McpTransport::Stdio {
        command: "definitely-not-a-real-binary-xyz".into(),
        args: vec![],
        env: BTreeMap::new(),
    };
    let manager = shale_mcp::McpManager::new();
    manager.upsert_server(config).await;
    assert!(manager.connect("bad").await.is_err());
    assert!(
        matches!(manager.status("bad"), Some(McpServerStatus::Error(m)) if m.contains("command not found"))
    );
}

#[cfg(unix)]
mod process_group_regression {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use shale_mcp::stdio::{SHUTDOWN_GRACE, SHUTDOWN_TERM_GRACE, StdioTransport};
    use shale_mcp::{
        TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEvent, transport_event_channel,
    };

    use crate::support::eventually;

    fn process_exists(pid: u32) -> bool {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        if pid <= 1 {
            return false;
        }
        // SAFETY: `sig == 0` performs an existence check only and sends no signal.
        if unsafe { kill(pid, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
    }

    async fn read_pid_file(path: &std::path::Path) -> u32 {
        assert!(
            eventually(Duration::from_secs(3), || {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
                    .is_some()
            })
            .await,
            "pid file {} was not populated",
            path.display()
        );
        std::fs::read_to_string(path)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap()
    }

    #[tokio::test]
    async fn stdio_shutdown_terminates_grandchild_and_closes_reader_task() {
        let dir = tempfile::tempdir().unwrap();
        let gc_pid_file = dir.path().join("grandchild.pid");
        let gc_pid_path = gc_pid_file.to_string_lossy().into_owned();

        // Wrapper shell spawns a sleeping grandchild (inheriting stdout, just
        // like `npx` -> `node`) and waits on it.
        let script = format!("sleep 60 &\necho $! > '{gc_pid_path}'\nwait");
        let (tx, mut rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let gc_pid = read_pid_file(&gc_pid_file).await;
        assert!(
            process_exists(gc_pid),
            "grandchild {gc_pid} should be running before shutdown"
        );

        let max_wait = SHUTDOWN_GRACE + SHUTDOWN_TERM_GRACE + Duration::from_secs(2);
        tokio::time::timeout(max_wait, transport.shutdown())
            .await
            .expect("shutdown timed out");

        assert!(
            eventually(Duration::from_secs(2), || !process_exists(gc_pid)).await,
            "grandchild {gc_pid} was orphaned after shutdown()"
        );

        // Because the grandchild was also terminated, stdout hit EOF and
        // `reader_task` emitted `TransportEvent::Closed` instead of leaking.
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, TransportEvent::Closed(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("reader_task leaked instead of seeing EOF after grandchild termination");
        assert!(closed);
    }

    #[tokio::test]
    async fn stdio_shutdown_sends_sigterm_before_sigkill_allowing_graceful_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let ready_file = dir.path().join("ready");
        let marker_file = dir.path().join("sigterm_cleaned");
        let ready_path = ready_file.to_string_lossy().into_owned();
        let marker_path = marker_file.to_string_lossy().into_owned();

        // Ignores stdin EOF, traps SIGTERM to flush state to disk, and exits 0.
        let script = format!(
            "trap 'echo cleaned > \"{marker_path}\"; exit 0' TERM\n\
             echo ready > '{ready_path}'\n\
             while :; do sleep 1; done"
        );
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        assert!(
            eventually(Duration::from_secs(3), || ready_file.exists()).await,
            "child did not install SIGTERM trap in time"
        );

        let max_wait = SHUTDOWN_GRACE + SHUTDOWN_TERM_GRACE + Duration::from_secs(2);
        tokio::time::timeout(max_wait, transport.shutdown())
            .await
            .expect("shutdown timed out");

        assert!(
            marker_file.exists(),
            "SIGTERM handler did not run before SIGKILL"
        );
    }

    #[tokio::test]
    async fn stdio_shutdown_escalates_sigterm_to_sigkill_for_trapped_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let gc_pid_file = dir.path().join("stubborn_grandchild.pid");
        let gc_pid_path = gc_pid_file.to_string_lossy().into_owned();

        // Both wrapper and grandchild ignore SIGTERM; only SIGKILL to the
        // process group can terminate the grandchild.
        let script = format!(
            "trap '' TERM\n\
             sh -c \"trap '' TERM; echo \\$\\$ > '{gc_pid_path}'; exec sleep 60\" &\n\
             wait"
        );
        let (tx, mut rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let gc_pid = read_pid_file(&gc_pid_file).await;
        assert!(
            process_exists(gc_pid),
            "stubborn grandchild {gc_pid} should be running before shutdown"
        );

        let max_wait = SHUTDOWN_GRACE + SHUTDOWN_TERM_GRACE + Duration::from_secs(3);
        tokio::time::timeout(max_wait, transport.shutdown())
            .await
            .expect("shutdown timed out waiting for SIGKILL escalation");

        assert!(
            eventually(Duration::from_secs(2), || !process_exists(gc_pid)).await,
            "SIGTERM-ignoring grandchild {gc_pid} survived shutdown()"
        );

        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, TransportEvent::Closed(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("reader_task did not close after SIGKILL escalation");
        assert!(closed);
    }

    #[tokio::test]
    async fn stdio_drop_without_shutdown_terminates_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let gc_pid_file = dir.path().join("drop_grandchild.pid");
        let gc_pid_path = gc_pid_file.to_string_lossy().into_owned();

        let script = format!("sleep 60 &\necho $! > '{gc_pid_path}'\nwait");
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let gc_pid = read_pid_file(&gc_pid_file).await;
        assert!(
            process_exists(gc_pid),
            "grandchild {gc_pid} should be running before drop"
        );

        drop(transport);

        assert!(
            eventually(Duration::from_secs(2), || !process_exists(gc_pid)).await,
            "grandchild {gc_pid} was orphaned after dropping StdioTransport"
        );
    }

    #[tokio::test]
    async fn stdio_cancelled_shutdown_terminates_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let gc_pid_file = dir.path().join("cancelled_grandchild.pid");
        let gc_pid_path = gc_pid_file.to_string_lossy().into_owned();

        let script = format!("sleep 60 &\necho $! > '{gc_pid_path}'\nwait");
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let gc_pid = read_pid_file(&gc_pid_file).await;
        assert!(
            process_exists(gc_pid),
            "grandchild {gc_pid} should be running before shutdown"
        );

        // Cancel shutdown() partway through SHUTDOWN_GRACE (simulating app
        // quit's drain timeout dropping the shutdown future).
        let timed_out = tokio::time::timeout(Duration::from_millis(150), transport.shutdown())
            .await
            .is_err();
        assert!(
            timed_out,
            "shutdown should still be waiting in SHUTDOWN_GRACE at 150ms"
        );
        drop(transport);

        assert!(
            eventually(Duration::from_secs(2), || !process_exists(gc_pid)).await,
            "grandchild {gc_pid} was orphaned after cancelling shutdown()"
        );
    }
}

#[cfg(unix)]
mod oversized_line_isolation {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use serde_json::json;
    use shale_mcp::stdio::StdioTransport;
    use shale_mcp::{
        MAX_MESSAGE_BYTES, McpError, TRANSPORT_EVENT_QUEUE_CAP, Transport, transport_event_channel,
    };

    #[tokio::test]
    async fn oversized_response_fails_only_matching_inflight_request() {
        // Wait for all 3 requests on stdin so all 3 are guaranteed in-flight
        // simultaneously, then emit an oversized response for id=2 followed by
        // normal responses for id=1 and id=3.
        let blocks = (MAX_MESSAGE_BYTES / 1024) + 1;
        let script = format!(
            "read _r1; read _r2; read _r3\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"blob\":\"'\n\
             dd if=/dev/zero bs=1024 count={blocks} 2>/dev/null | tr '\\0' 'a'\n\
             printf '\"}}\\n'\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"ok\":1}}}}\\n'\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"ok\":3}}}}\\n'\n"
        );
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let (r1, r2, r3) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                transport.request(1, "tools/call", Some(json!({"name": "first"}))),
                transport.request(2, "tools/call", Some(json!({"name": "huge"}))),
                transport.request(3, "tools/call", Some(json!({"name": "third"}))),
            )
        })
        .await
        .expect("requests timed out");

        assert_eq!(r1.expect("request 1 should succeed"), json!({"ok": 1}));
        assert!(
            matches!(r2, Err(McpError::ResponseTooLarge(limit)) if limit == MAX_MESSAGE_BYTES),
            "request 2 must fail with ResponseTooLarge, got: {r2:?}"
        );
        assert_eq!(r3.expect("request 3 should succeed"), json!({"ok": 3}));

        transport.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_notification_stray_log_and_server_request_leave_inflight_requests_intact() {
        // Wait for both client requests on stdin, then emit:
        // 1. an oversized notification whose nested params contain `"id": 10`,
        // 2. an oversized non-JSON stray log line,
        // 3. an oversized server-initiated request with `"id": 11` + `"method": "ping"`,
        // followed by the real responses for client requests 10 and 11.
        let blocks = (MAX_MESSAGE_BYTES / 1024) + 1;
        let script = format!(
            "read _r1; read _r2\n\
             printf '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/log\",\"params\":{{\"id\":10,\"blob\":\"'\n\
             dd if=/dev/zero bs=1024 count={blocks} 2>/dev/null | tr '\\0' 'n'\n\
             printf '\"}}\\n'\n\
             printf 'STRAY LOG LINE: '\n\
             dd if=/dev/zero bs=1024 count={blocks} 2>/dev/null | tr '\\0' 'l'\n\
             printf '\\n'\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"ping\",\"params\":{{\"pad\":\"'\n\
             dd if=/dev/zero bs=1024 count={blocks} 2>/dev/null | tr '\\0' 'p'\n\
             printf '\"}}\\n'\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":10,\"result\":{{\"ok\":10}}}}\\n'\n\
             printf '{{\"jsonrpc\":\"2.0\",\"id\":11,\"result\":{{\"ok\":11}}}}\\n'\n"
        );
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();

        let (r10, r11) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                transport.request(10, "tools/list", None),
                transport.request(11, "tools/call", Some(json!({"name": "second"}))),
            )
        })
        .await
        .expect("requests timed out");

        assert_eq!(r10.expect("request 10 should succeed"), json!({"ok": 10}));
        assert_eq!(r11.expect("request 11 should succeed"), json!({"ok": 11}));

        transport.shutdown().await;
    }
}

/// A `SIGKILL`ed or crashed Shale cannot shut its servers down, so on Linux the
/// kernel does it. The test runs this binary again to have a parent it can kill.
#[cfg(target_os = "linux")]
mod parent_death {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use shale_mcp::stdio::StdioTransport;
    use shale_mcp::{TRANSPORT_EVENT_QUEUE_CAP, transport_event_channel};

    use crate::support::eventually;

    const PID_FILE_ENV: &str = "SHALE_TEST_PARENT_DEATH_PID_FILE";

    /// Whether `pid` still runs. A zombie that nobody has reaped yet does not count.
    fn is_running(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, fields)| !fields.starts_with(['Z', 'X']))
        })
    }

    fn read_pid(path: &Path) -> Option<u32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    /// Body of the parent process. Does nothing in a normal test run.
    #[tokio::test]
    async fn parent_process() {
        let Some(pid_file) = std::env::var_os(PID_FILE_ENV) else {
            return;
        };
        // `sleep` never reads stdin, so EOF alone does not stop it.
        let script = format!(
            "echo $$ > '{}'; exec sleep 300",
            Path::new(&pid_file).display()
        );
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let _transport =
            StdioTransport::spawn("sh", &["-c".to_owned(), script], &BTreeMap::new(), tx).unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
    }

    #[tokio::test]
    async fn server_is_terminated_when_shale_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let mut parent = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "parent_death::parent_process", "--nocapture"])
            .env(PID_FILE_ENV, &pid_file)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let started = eventually(Duration::from_secs(10), || read_pid(&pid_file).is_some()).await;
        let server = read_pid(&pid_file);
        let was_running = server.is_some_and(is_running);
        parent.kill().unwrap();
        parent.wait().unwrap();
        assert!(started && was_running, "server did not start");

        let server = server.unwrap();
        let stopped = eventually(Duration::from_secs(5), || !is_running(server)).await;
        if !stopped {
            let _ = Command::new("kill").arg(server.to_string()).status();
        }
        assert!(stopped, "server {server} outlived its killed parent");
    }
}

#[tokio::test]
async fn a_server_with_missing_parts_is_never_started() {
    let fx = StdioFixture::new();
    let without_argument = fx.config("ref", &["[REDACTED]"]);
    let mut without_value = fx.config("ref", &[]);
    let shale_core::McpTransport::Stdio { env, .. } = &mut without_value.transport else {
        panic!("a command was expected");
    };
    env.insert("API_TOKEN".into(), "[REDACTED]".into());
    let http = |url: &str, value: &str| shale_core::McpServerConfig {
        transport: shale_core::McpTransport::Http {
            url: url.into(),
            headers: BTreeMap::from([("Authorization".into(), value.into())]),
        },
        ..without_argument.clone()
    };
    for (config, missing) in [
        (without_argument.clone(), "argument "),
        (without_value, "variable API_TOKEN"),
        (
            http("http://127.0.0.1:9/[REDACTED]/mcp", "x"),
            "the address",
        ),
        (
            http("http://127.0.0.1:9/mcp?[REDACTED]", "x"),
            "the address",
        ),
        (
            http("http://127.0.0.1:9/mcp", "[REDACTED]"),
            "header Authorization",
        ),
    ] {
        let manager = shale_mcp::McpManager::new();
        manager.upsert_server(config).await;
        let (_, reason) = manager.missing_parts_reason("ref").unwrap();
        assert!(reason.contains(missing), "{reason}");
        let error = manager.connect("ref").await.unwrap_err();
        assert!(
            matches!(&error, McpError::InvalidConfig(text) if *text == reason),
            "{error}"
        );
    }
    assert!(fx.log_lines().is_empty(), "nothing was started");
}
