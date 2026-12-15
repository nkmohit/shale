//! Regression tests for Issue #52 (stdio/HTTP transport lifecycle & hardening)
//! and the `shale-mcp` halves of Issues #51 (SSRF, DNS validation, HTTPS, headers)
//! and #55 (tools/list pagination/caps and strict JSON-RPC framing).

mod support;

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{Value, json};
use shale_core::{McpServerConfig, McpServerStatus, McpTransport, ToolCallRecord};
use shale_mcp::client::{
    MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_SCHEMA_BYTES, MAX_TOOLS, MAX_TOTAL_TOOL_METADATA_BYTES,
};
use shale_mcp::http::{
    HttpTransport, MAX_SERVER_REQUESTS_PER_RESPONSE, ValidatingDnsResolver, is_blocked_ip,
};
use shale_mcp::jsonrpc;
use shale_mcp::stdio::StdioTransport;
use shale_mcp::{
    ClientOptions, MAX_MESSAGE_BYTES, McpClient, McpError, McpManager, McpResult,
    TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEvent, transport_event_channel,
};
use support::eventually;
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct StaticResolver {
    addrs: Vec<SocketAddr>,
    calls: Arc<AtomicUsize>,
}

impl StaticResolver {
    fn new(ips: Vec<IpAddr>) -> (Arc<Self>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let addrs = ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect();
        (
            Arc::new(Self {
                addrs,
                calls: Arc::clone(&calls),
            }),
            calls,
        )
    }
}

impl Resolve for StaticResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let addrs = self.addrs.clone();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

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
        eventually(Duration::from_secs(2), || {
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

// ---------------------------------------------------------------------------
// 5. Issue #52: HTTP server-request reply cap & stalled reply timeout
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct FloodServerState {
    reply_hits: Arc<AtomicUsize>,
    stall_replies: bool,
    ping_count: usize,
}

async fn flood_mcp_handler(State(state): State<FloodServerState>, body: String) -> Response {
    let val: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    // Client reply to a server-initiated request has `result` or `error` (no `method`).
    if val.get("method").is_none() {
        state.reply_hits.fetch_add(1, Ordering::SeqCst);
        if state.stall_replies {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap();
    }

    let id = val["id"].clone();
    let mut sse = String::new();
    for i in 0..state.ping_count {
        sse.push_str(&format!(
            "data: {{\"jsonrpc\":\"2.0\",\"id\":\"srv-{i}\",\"method\":\"ping\"}}\n\n"
        ));
    }
    sse.push_str(&format!(
        "data: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"ok\":true}}}}\n\n"
    ));

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )
        .body(Body::from(sse))
        .unwrap()
}

#[tokio::test]
async fn http_caps_server_request_reply_amplification_in_sse_stream() {
    let reply_hits = Arc::new(AtomicUsize::new(0));
    let state = FloodServerState {
        reply_hits: Arc::clone(&reply_hits),
        stall_replies: false,
        ping_count: 40,
    };
    let app = Router::new()
        .route("/mcp", post(flood_mcp_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        HttpTransport::new(&format!("http://{addr}/mcp"), &BTreeMap::new(), tx).unwrap();

    let result = tokio::time::timeout(
        Duration::from_secs(5),
        transport.request(1, "tools/call", Some(json!({}))),
    )
    .await
    .expect("SSE flood timed out")
    .expect("expected final JSON-RPC response");
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(
        reply_hits.load(Ordering::SeqCst),
        MAX_SERVER_REQUESTS_PER_RESPONSE,
        "server reply count must be capped at MAX_SERVER_REQUESTS_PER_RESPONSE"
    );
}

#[tokio::test]
async fn http_times_out_stalled_server_request_replies_without_compounding() {
    let reply_hits = Arc::new(AtomicUsize::new(0));
    let state = FloodServerState {
        reply_hits: Arc::clone(&reply_hits),
        stall_replies: true,
        ping_count: 10,
    };
    let app = Router::new()
        .route("/mcp", post(flood_mcp_handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport =
        HttpTransport::new(&format!("http://{addr}/mcp"), &BTreeMap::new(), tx).unwrap();

    // Even with 10 stalled server pings, only 1 reply times out (~3s), and the
    // remaining pings are skipped so the client still receives the real result
    // well within 6s.
    let result = tokio::time::timeout(
        Duration::from_secs(6),
        transport.request(1, "tools/call", Some(json!({}))),
    )
    .await
    .expect("stalled SSE replies hung past bounded timeout")
    .expect("expected final JSON-RPC response");
    assert_eq!(result, json!({"ok": true}));
    assert_eq!(
        reply_hits.load(Ordering::SeqCst),
        1,
        "should stop replying after first timeout to avoid compounding stalls"
    );
}

// ---------------------------------------------------------------------------
// 6. Issue #51: Plaintext remote http://, reserved headers, expanded CIDRs, DNS
// ---------------------------------------------------------------------------

#[test]
fn http_rejects_plaintext_remote_http_and_allows_loopback_or_https() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();

    for rejected in [
        "http://example.com/mcp",
        "http://mcp.internal.corp:8080/mcp",
        "http://192.168.1.50:8080/mcp",
        "http://10.0.0.5:8080/mcp",
        "http://[fc00::1]:8080/mcp",
        "http://service.local/mcp",
    ] {
        let err = HttpTransport::new(rejected, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected plaintext remote http rejection for {rejected}"));
        assert!(
            matches!(err, McpError::InvalidConfig(ref m) if m.contains("https://")),
            "unexpected error for {rejected}: {err:?}"
        );
    }

    for allowed in [
        "http://127.0.0.1:8080/mcp",
        "http://127.0.0.2:8080/mcp",
        "http://[::1]:8080/mcp",
        "http://localhost:8080/mcp",
        "http://dev.localhost:8080/mcp",
        "https://mcp.example.com/v1",
        "https://192.168.1.50/mcp",
    ] {
        assert!(
            HttpTransport::new(allowed, &none, tx.clone()).is_ok(),
            "expected allowed URL: {allowed}"
        );
    }
}

#[test]
fn http_rejects_reserved_and_hop_by_hop_headers() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    for reserved in [
        "Host",
        "HOST",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Keep-Alive",
        "Proxy-Connection",
        "Proxy-Authenticate",
        "Proxy-Authorization",
        "TE",
        "Trailer",
        "Upgrade",
        "Cookie",
        "cOoKiE",
        "Content-Type",
        "Accept",
        "Mcp-Session-Id",
        "MCP-PROTOCOL-VERSION",
    ] {
        let headers = BTreeMap::from([(reserved.to_owned(), "evil".to_owned())]);
        let err = HttpTransport::new("https://mcp.example.com/v1", &headers, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected reserved header rejection for `{reserved}`"));
        assert!(
            matches!(err, McpError::InvalidConfig(ref m) if m.contains("reserved")),
            "unexpected error for `{reserved}`: {err:?}"
        );
    }

    // Legitimate auth and custom headers remain allowed.
    let ok_headers = BTreeMap::from([
        ("Authorization".to_owned(), "Bearer tok".to_owned()),
        ("X-Custom-Tenant".to_owned(), "acme".to_owned()),
    ]);
    assert!(HttpTransport::new("https://mcp.example.com/v1", &ok_headers, tx).is_ok());
}

#[test]
fn http_blocks_expanded_metadata_cgnat_this_network_and_ipv6_transition_ranges() {
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let none = BTreeMap::new();

    let blocked_urls = [
        "https://[fd00:ec2::254]/latest/meta-data",
        "http://[fd00:ec2::254]/latest/meta-data",
        "https://100.100.100.200/latest/meta-data",
        "https://100.64.0.1/mcp",
        "https://100.127.255.254/mcp",
        "https://0.1.2.3/mcp",
        "https://[::169.254.169.254]/mcp",
        "https://[::ffff:100.100.100.200]/mcp",
        "https://[::ffff:0.1.2.3]/mcp",
        "https://[64:ff9b::169.254.169.254]/mcp",
        "https://[64:ff9b:1::169.254.169.254]/mcp",
        "https://[2002:a9fe:a9fe::1]/mcp",
        "https://[2001:0000:4136:e378:8000:63bf:3fff:fdd2]/mcp",
        "https://240.0.0.1/mcp",
    ];
    for url in blocked_urls {
        let err = HttpTransport::new(url, &none, tx.clone())
            .err()
            .unwrap_or_else(|| panic!("expected CIDR/SSRF block for {url}"));
        assert!(
            matches!(err, McpError::InvalidConfig(_)),
            "unexpected error for {url}: {err:?}"
        );
    }

    // Direct IP checks (including boundary & loopback preservation).
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(0, 1, 2, 3))));
    assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))));
    assert!(is_blocked_ip(IpAddr::V6(
        "fd00:ec2::254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "::169.254.169.254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "64:ff9b::169.254.169.254".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "2002:a9fe:a9fe::1".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(is_blocked_ip(IpAddr::V6(
        "2001:0000::1".parse::<Ipv6Addr>().unwrap()
    )));

    // Loopback and normal public IPs must NOT be blocked.
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    assert!(!is_blocked_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    assert!(!is_blocked_ip(IpAddr::V6(
        "::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()
    )));
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))));
}

#[tokio::test]
async fn http_connect_time_dns_validation_blocks_rebinding_and_metadata_ips() {
    let blocked_cases: &[(&str, Vec<IpAddr>)] = &[
        (
            "https://rebind-imds.example.com/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "https://rebind-mapped.example.com/mcp",
            vec![IpAddr::V6("::ffff:169.254.169.254".parse().unwrap())],
        ),
        (
            "https://rebind-ec2.example.com/mcp",
            vec![IpAddr::V6("fd00:ec2::254".parse().unwrap())],
        ),
        (
            "https://rebind-cgnat.example.com/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200))],
        ),
        (
            "https://rebind-mixed.example.com/mcp",
            vec![
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            ],
        ),
        (
            // Plaintext `http://localhost` resolving to a non-loopback IP must be blocked!
            "http://localhost:8080/mcp",
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))],
        ),
    ];

    for (url, ips) in blocked_cases {
        let (mock_resolver, calls) = StaticResolver::new(ips.clone());
        let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport =
            HttpTransport::new_with_resolver(url, &BTreeMap::new(), tx, mock_resolver).unwrap();
        let err = transport
            .request(1, "initialize", Some(json!({})))
            .await
            .expect_err(&format!("expected DNS SSRF block for {url} -> {ips:?}"));
        assert!(
            matches!(err, McpError::Http(_)),
            "unexpected error for {url}: {err:?}"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 1,
            "custom resolver was not invoked for {url}"
        );
    }

    // ValidatingDnsResolver directly allows loopback when `loopback_only = true`
    // and connects cleanly to a local server via `http://localhost:<port>/mcp`.
    let app = Router::new().route(
        "/mcp",
        post(|| async {
            Response::builder()
                .status(StatusCode::OK)
                .header(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/json"),
                )
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
                ))
                .unwrap()
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let (ok_resolver, ok_calls) = StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver(
        &format!("http://localhost:{port}/mcp"),
        &BTreeMap::new(),
        tx,
        ok_resolver,
    )
    .unwrap();
    let res = transport
        .request(1, "ping", Some(json!({})))
        .await
        .expect("loopback DNS resolution must succeed");
    assert_eq!(res, json!({"ok": true}));
    assert_eq!(ok_calls.load(Ordering::SeqCst), 1);

    // Ensure ValidatingDnsResolver rejects empty address lists as well.
    let (empty_resolver, _) = StaticResolver::new(vec![]);
    let _ = ValidatingDnsResolver::with_resolver(empty_resolver.clone(), false);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver(
        "https://empty.example.com/mcp",
        &BTreeMap::new(),
        tx,
        empty_resolver,
    )
    .unwrap();
    assert!(transport.request(1, "ping", None).await.is_err());
}

#[tokio::test]
async fn http_proxy_preflight_blocks_metadata_rebinding_before_connect() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind proxy canary");
    let port = listener.local_addr().expect("local addr").port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_task = Arc::clone(&accepts);
    let handle = tokio::spawn(async move {
        while let Ok((_sock, _)) = listener.accept().await {
            accepts_task.fetch_add(1, Ordering::SeqCst);
        }
    });

    let (resolver, calls) =
        StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver_and_proxy(
        "https://rebind-imds.example.com/mcp",
        &BTreeMap::new(),
        tx,
        resolver,
        &format!("http://127.0.0.1:{port}"),
    )
    .expect("construct proxied transport");
    let err = transport
        .request(1, "initialize", Some(json!({})))
        .await
        .expect_err("proxied MCP client must block metadata rebinding");
    assert!(
        matches!(err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
        "unexpected error: {err:?}"
    );
    assert!(
        calls.load(Ordering::SeqCst) >= 1,
        "proxy path never resolved the target"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        0,
        "blocked target was sent to the proxy"
    );
    handle.abort();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind open proxy canary");
    let open_port = listener.local_addr().expect("local addr").port();
    let open_accepts = Arc::new(AtomicUsize::new(0));
    let open_task = Arc::clone(&open_accepts);
    let open_handle = tokio::spawn(async move {
        while let Ok((_sock, _)) = listener.accept().await {
            open_task.fetch_add(1, Ordering::SeqCst);
        }
    });
    let (ok_resolver, ok_calls) =
        StaticResolver::new(vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]);
    let (tx, _rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = HttpTransport::new_with_resolver_and_proxy(
        "https://rebind-imds.example.com/mcp",
        &BTreeMap::new(),
        tx,
        ok_resolver,
        &format!("http://127.0.0.1:{open_port}"),
    )
    .expect("construct proxied transport");
    let open_err = tokio::time::timeout(
        Duration::from_secs(3),
        transport.request(1, "initialize", Some(json!({}))),
    )
    .await
    .expect("public target via proxy should finish against the canary")
    .expect_err("fake proxy does not complete the HTTPS tunnel");
    assert!(
        !matches!(open_err, McpError::Http(ref msg) if msg.contains("blocked by SSRF policy")),
        "public address must not be rejected by SSRF policy: {open_err:?}"
    );
    assert!(ok_calls.load(Ordering::SeqCst) >= 1);
    let deadline = Instant::now() + Duration::from_secs(2);
    while open_accepts.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        open_accepts.load(Ordering::SeqCst) >= 1,
        "allowed target never reached the proxy"
    );
    open_handle.abort();
}

// ---------------------------------------------------------------------------
// 7. Issue #55: tools/list cursor loops, dedup, name validation & size caps
// ---------------------------------------------------------------------------

type ToolsListHandler = Box<dyn Fn(Option<&str>, usize) -> Value + Send + Sync>;

struct MockToolsTransport {
    list_calls: Arc<AtomicUsize>,
    handler: ToolsListHandler,
}

#[async_trait]
impl Transport for MockToolsTransport {
    async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-tools", "version": "1.0"}
            })),
            "tools/list" => {
                let call_idx = self.list_calls.fetch_add(1, Ordering::SeqCst);
                let cursor = params
                    .as_ref()
                    .and_then(|p| p.get("cursor"))
                    .and_then(Value::as_str);
                Ok((self.handler)(cursor, call_idx))
            }
            other => Err(McpError::Protocol(format!("unexpected method {other}"))),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

#[tokio::test]
async fn client_breaks_duplicate_and_cyclic_tools_list_pagination_loops() {
    // 1. Self-repeating cursor ("same-cursor" -> "same-cursor"): must stop after 2 calls.
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(|_cursor, _idx| {
            json!({
                "tools": [{"name": "t1", "description": "tool 1"}],
                "nextCursor": "same-cursor"
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("loop".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
    assert_eq!(client.tools().len(), 1);
    assert_eq!(client.tools()[0].name, "t1");

    // 2. Multi-step cycle (None -> "c1" -> "c2" -> "c1"): must stop after 3 calls.
    let cycle_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&cycle_calls),
        handler: Box::new(|cursor, _idx| match cursor {
            None => json!({"tools": [{"name": "a"}], "nextCursor": "c1"}),
            Some("c1") => json!({"tools": [{"name": "b"}], "nextCursor": "c2"}),
            Some("c2") => json!({"tools": [{"name": "c"}], "nextCursor": "c1"}),
            _ => json!({"tools": []}),
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("cycle".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(cycle_calls.load(Ordering::SeqCst), 3);
    let names: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn client_deduplicates_validates_names_and_caps_tool_metadata() {
    let huge_desc = "é".repeat(MAX_TOOL_DESCRIPTION_BYTES); // > 2x cap, multi-byte UTF-8
    let huge_schema = json!({
        "type": "object",
        "properties": {
            "blob": {"type": "string", "description": "x".repeat(MAX_TOOL_SCHEMA_BYTES + 1024)}
        }
    });
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(move |cursor, _idx| match cursor {
            None => json!({
                "tools": [
                    {"name": "", "description": "empty"},
                    {"name": "   ", "description": "whitespace"},
                    {"name": "bad\nname", "description": "newline"},
                    {"name": "bad\0name", "description": "nul"},
                    {"name": "bad\x1bname", "description": "esc"},
                    {"name": "a".repeat(300), "description": "too long"},
                    {"name": "good_tool", "description": "first-wins"},
                    {"name": "good_tool", "description": "duplicate-same-page"},
                    {"name": "long_desc_tool", "description": huge_desc},
                    {"name": "huge_schema_tool", "description": "ok", "inputSchema": huge_schema}
                ],
                "nextCursor": "p2"
            }),
            Some("p2") => json!({
                "tools": [
                    {"name": "good_tool", "description": "duplicate-next-page"},
                    {"name": "second_tool", "description": "valid"}
                ]
            }),
            _ => json!({"tools": []}),
        }),
    });

    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("caps".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();

    let tools = client.tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["good_tool", "long_desc_tool", "second_tool"]);
    assert_eq!(tools[0].description, "first-wins");
    assert!(tools[1].description.len() <= MAX_TOOL_DESCRIPTION_BYTES);
    assert!(tools[1].description.contains("[truncated]"));
}

#[tokio::test]
async fn client_enforces_max_tools_and_aggregate_metadata_byte_cap() {
    // 1. More than MAX_TOOLS unique tools are capped at MAX_TOOLS.
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(|_cursor, idx| {
            let tools: Vec<Value> = (0..150)
                .map(|i| json!({"name": format!("tool_{idx}_{i}"), "description": "ok"}))
                .collect();
            json!({
                "tools": tools,
                "nextCursor": format!("page-{}", idx + 1)
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("many".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.tools().len(), MAX_TOOLS);

    // 2. Aggregate metadata bytes across tools stay within MAX_TOTAL_TOOL_METADATA_BYTES.
    let medium_schema = json!({
        "type": "object",
        "properties": {
            "p": {"type": "string", "description": "z".repeat(48 * 1024)}
        }
    });
    let agg_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&agg_calls),
        handler: Box::new(move |_cursor, idx| {
            let tools: Vec<Value> = (0..20)
                .map(|i| {
                    json!({
                        "name": format!("heavy_{idx}_{i}"),
                        "description": "d".repeat(4096),
                        "inputSchema": medium_schema
                    })
                })
                .collect();
            json!({
                "tools": tools,
                "nextCursor": format!("h-{}", idx + 1)
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("heavy".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    let tools = client.tools();
    assert!(!tools.is_empty());
    assert!(tools.len() < MAX_TOOLS);
    let total_bytes: usize = tools
        .iter()
        .map(|t| {
            t.name.len() + t.description.len() + serde_json::to_vec(&t.input_schema).unwrap().len()
        })
        .sum();
    assert!(
        total_bytes <= MAX_TOTAL_TOOL_METADATA_BYTES,
        "aggregate metadata {total_bytes} exceeded {MAX_TOTAL_TOOL_METADATA_BYTES}"
    );
}

// ---------------------------------------------------------------------------
// 8. Issue #55: Strict JSON-RPC frame classification
// ---------------------------------------------------------------------------

#[test]
fn jsonrpc_rejects_hybrid_method_response_and_malformed_error_objects() {
    let malformed = [
        // Hybrid request + result/error frames.
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","error":{"code":-32600,"message":"bad"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/x","result":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/x","error":{"code":-32600,"message":"bad"}}"#,
        // Error object missing required `code` or `message` or wrong types.
        r#"{"jsonrpc":"2.0","id":1,"error":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"message":"missing code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":"-32600","message":"string code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":1.5,"message":"float code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":123}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":null}}"#,
    ];
    for frame in malformed {
        let err = jsonrpc::parse_payload(frame.as_bytes())
            .expect_err(&format!("expected protocol rejection for {frame}"));
        assert!(
            matches!(err, McpError::Protocol(_)),
            "unexpected error for {frame}: {err:?}"
        );
    }

    // Valid error frame with integer code and string message still parses.
    let parsed = jsonrpc::parse_payload(
        br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"invalid params"}}"#,
    )
    .expect("valid error frame must parse");
    assert_eq!(parsed.len(), 1);
}
