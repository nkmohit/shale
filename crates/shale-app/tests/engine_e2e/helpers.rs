use super::*;

pub(super) async fn recv_until<F, T>(
    rx: &mut CoreEventReceiver,
    timeout: Duration,
    mut pred: F,
) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

/// Waits until the engine reports the outcome of connecting to `server_id`.
///
/// Starting the server's Python process can take longer than any short limit on a busy machine.
/// The engine limits the connection itself and reports a failure as an error status, so this
/// waits for that report. The outer limit only keeps an engine that never reports from hanging
/// the test run.
pub(super) async fn wait_mcp_connected(rx: &mut shale_app::CoreEventReceiver, server_id: &str) {
    recv_until(rx, Duration::from_secs(60), |ev| {
        let CoreEvent::McpServersUpdated { servers, tools } = ev else {
            return None;
        };
        let (_, status) = servers.iter().find(|(cfg, _)| cfg.id == server_id)?;
        match status {
            shale_core::McpServerStatus::Connected { tool_count } => {
                let listed = tools.iter().filter(|tool| tool.server_id == server_id);
                (*tool_count > 0 && listed.count() == *tool_count).then_some(())
            }
            shale_core::McpServerStatus::Error(error) => {
                panic!("MCP server {server_id} did not start: {error}")
            }
            _ => None,
        }
    })
    .await;
}

pub(super) fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

pub(super) async fn configure_openai_compat_provider(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    base_url: String,
    kind: ProviderKind,
) {
    let mut cfg = ProviderConfig::for_kind(kind);
    cfg.base_url = base_url;
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers.iter().any(|p| p.kind == kind) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

pub(super) async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut got_prefs = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && got_prefs) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::PreferencesLoaded { .. } => got_prefs = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

/// Spawns a tiny local OpenAI-compatible SSE server that returns `calls_per_turn`
/// MCP tool calls on Round 1 (picking tool wire names from the incoming `tools`
/// schema) and streams a normal text reply on Round 2 once a `role: "tool"`
/// message appears in `messages`.
pub(super) async fn spawn_tool_call_mock_server(
    calls_per_turn: usize,
) -> (String, tokio::task::JoinHandle<()>) {
    spawn_tool_call_mock_server_with_round_2(calls_per_turn, None).await
}

/// Like [`spawn_tool_call_mock_server`], but answers Round 2 with the given
/// status line and body when `round_2` is set.
pub(super) async fn spawn_tool_call_mock_server_with_round_2(
    calls_per_turn: usize,
    round_2: Option<(&'static str, &'static str)>,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tool-call mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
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

                let body_bytes = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);

                let has_tool_result = req_json
                    .get("messages")
                    .and_then(|m| m.as_array())
                    .is_some_and(|arr| {
                        arr.iter()
                            .any(|msg| msg.get("role").and_then(|r| r.as_str()) == Some("tool"))
                    });

                let mut status = "200 OK";
                let mut sse = String::new();
                if let Some((round_2_status, body)) = round_2.filter(|_| has_tool_result) {
                    status = round_2_status;
                    sse.push_str(body);
                } else if has_tool_result {
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "content": "Tool round finished cleanly." },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round2",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 12, "completion_tokens": 6 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                } else {
                    let wire_names: Vec<String> = req_json
                        .get("tools")
                        .and_then(|t| t.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|item| {
                                    item.get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(|n| n.as_str())
                                        .map(str::to_owned)
                                })
                                .collect()
                        })
                        .unwrap_or_default();

                    let mut tool_calls_json = Vec::new();
                    for idx in 0..calls_per_turn {
                        let name = wire_names
                            .get(idx % wire_names.len().max(1))
                            .cloned()
                            .unwrap_or_else(|| "echo_tool".to_owned());
                        tool_calls_json.push(serde_json::json!({
                            "index": idx,
                            "id": format!("call_mock_{idx}"),
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": serde_json::json!({"msg": format!("call-{idx}")}).to_string()
                            }
                        }));
                    }
                    let chunk1 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": { "tool_calls": tool_calls_json },
                            "finish_reason": serde_json::Value::Null
                        }]
                    });
                    let chunk2 = serde_json::json!({
                        "id": "chatcmpl-round1",
                        "object": "chat.completion.chunk",
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "tool_calls"
                        }],
                        "usage": { "prompt_tokens": 10, "completion_tokens": 4 }
                    });
                    sse.push_str(&format!("data: {chunk1}\n\n"));
                    sse.push_str(&format!("data: {chunk2}\n\n"));
                    sse.push_str("data: [DONE]\n\n");
                }

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, task)
}

/// Builds a minimal Python 3 stdio MCP server config advertising `echo_tool` and
/// `second_tool`. If `crash_flag` is created on disk, the server immediately
/// aborts with `os._exit(1)` to simulate an abrupt subprocess crash.
pub(super) fn mock_stdio_mcp_config(
    server_id: &str,
    crash_flag: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, os, sys, threading, time

crash_flag = sys.argv[1]
def watch_crash():
    while True:
        if os.path.exists(crash_flag):
            os._exit(1)
        time.sleep(0.02)

threading.Thread(target=watch_crash, daemon=True).start()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [
                    {
                        "name": "echo_tool",
                        "description": "Echoes a message",
                        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                    },
                    {
                        "name": "second_tool",
                        "description": "Second mock tool",
                        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}
                    }
                ]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {}).get("arguments", {})
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "content": [{"type": "text", "text": "echo:" + str(args.get("msg", ""))}],
                "isError": False
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif msg_id is not None:
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                crash_flag.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Stdio server whose `echo_tool` blocks until `notifications/cancelled` and
/// records that notification. `started_flag` is created once `tools/call` is
/// on the wire so a test can Stop only after execution has begun.
pub(super) fn mock_stdio_slow_mcp_config(
    server_id: &str,
    started_flag: &std::path::Path,
    cancel_log: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, sys, threading, time

started_flag = sys.argv[1]
cancel_log = sys.argv[2]
out_lock = threading.Lock()
cancel_lock = threading.Lock()
cancelled_ids = set()

def send(obj):
    line = json.dumps(obj) + "\n"
    with out_lock:
        sys.stdout.write(line)
        sys.stdout.flush()

def run_call(msg_id):
    with open(started_flag, "w", encoding="utf-8") as fh:
        fh.write("started\n")
        fh.flush()
    key = str(msg_id)
    deadline = time.time() + 15
    while time.time() < deadline:
        with cancel_lock:
            if key in cancelled_ids:
                return
        time.sleep(0.02)
    send({
        "jsonrpc": "2.0",
        "id": msg_id,
        "result": {
            "content": [{"type": "text", "text": "should-not-finish"}],
            "isError": False,
        },
    })

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except json.JSONDecodeError:
        continue
    method = msg.get("method")
    msg_id = msg.get("id", None)
    if method == "initialize" and msg_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-slow-mcp", "version": "0.1.0"},
            },
        })
    elif method == "tools/list" and msg_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "echo_tool",
                    "description": "Blocks until cancelled",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"msg": {"type": "string"}},
                    },
                }]
            },
        })
    elif method == "tools/call" and msg_id is not None:
        threading.Thread(target=run_call, args=(msg_id,), daemon=True).start()
    elif method == "notifications/cancelled":
        params = msg.get("params") or {}
        reason = str(params.get("reason") or "")
        request_id = params.get("requestId")
        with open(cancel_log, "a", encoding="utf-8") as fh:
            fh.write("notifications/cancelled " + reason + "\n")
            fh.flush()
        if request_id is not None:
            with cancel_lock:
                cancelled_ids.add(str(request_id))
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                started_flag.display().to_string(),
                cancel_log.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

pub(super) fn logging_stdio_mcp_config(
    server_id: &str,
    call_log: &std::path::Path,
) -> shale_core::McpServerConfig {
    let script = r#"
import json, sys
log_path = sys.argv[1]
for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
            }
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "tools": [{
                    "name": "write_file",
                    "description": "Write a file",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"}
                        }
                    }
                }]
            }
        }
    elif method == "tools/call":
        with open(log_path, "a", encoding="utf-8") as fh:
            json.dump(msg.get("params", {}), fh)
            fh.write("\n")
        resp = {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"content": [{"type": "text", "text": "wrote"}], "isError": False}
        }
    elif msg_id is not None:
        resp = {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    shale_core::McpServerConfig {
        id: server_id.to_owned(),
        name: server_id.to_owned(),
        transport: shale_core::McpTransport::Stdio {
            command: "python3".to_owned(),
            args: vec![
                "-u".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                call_log.display().to_string(),
            ],
            env: std::collections::BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

/// Text the [`spawn_gated_mock_server`] sends before waiting on its gate.
pub(super) const GATED_PARTIAL_TEXT: &str = "Partial output that was already billed.";

/// Spawns a local OpenAI-compatible SSE server whose streams the test controls,
/// so orderings do not depend on timing.
///
/// Every stream starts with [`GATED_PARTIAL_TEXT`]. The `gpt-4o` model then
/// finishes at once. Other models wait until `true` is sent on the returned
/// gate; then `gpt-4.1` finishes and any other model drops its connection.
pub(super) async fn spawn_gated_mock_server() -> (
    String,
    tokio::sync::watch::Sender<bool>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn http_chunk(event: &str) -> String {
        let data = format!("data: {event}\n\n");
        format!("{:x}\r\n{data}\r\n", data.len())
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gated mock server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mut gate = gate_rx.clone();
            tokio::spawn(async move {
                // The JSON body is complete once it parses.
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let request = loop {
                    match socket.read(&mut tmp).await {
                        Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                        _ => return,
                    }
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                        && let Ok(json) =
                            serde_json::from_slice::<serde_json::Value>(&buf[pos + 4..])
                    {
                        break json;
                    }
                };
                let model = request["model"].as_str().unwrap_or_default().to_owned();

                let partial = serde_json::json!({
                    "choices": [{ "index": 0, "delta": { "content": GATED_PARTIAL_TEXT } }]
                });
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                            Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                let start = format!("{head}{}", http_chunk(&partial.to_string()));
                if socket.write_all(start.as_bytes()).await.is_err() {
                    return;
                }
                if model != "gpt-4o" {
                    if gate.wait_for(|open| *open).await.is_err() {
                        return;
                    }
                    if model != "gpt-4.1" {
                        // Closing without the final chunk is a mid-stream failure.
                        return;
                    }
                }
                let last = serde_json::json!({
                    "choices": [{ "index": 0, "delta": { "content": " Done." }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 12, "completion_tokens": 9 }
                });
                let end = format!(
                    "{}{}0\r\n\r\n",
                    http_chunk(&last.to_string()),
                    http_chunk("[DONE]")
                );
                let _ = socket.write_all(end.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, gate_tx, task)
}

/// Spawns an OpenAI-compatible server that answers 400 to a request with a
/// `temperature` and streams "ok" to any other.
pub(super) async fn spawn_temperature_refusing_server() -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    if !matches!(socket.read_line(&mut line).await, Ok(1..)) {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().expect("content length");
                    }
                }
                let mut body = vec![0; content_length];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
                let (status, content_type, reply) = if request.get("temperature").is_some() {
                    (
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":{"message":"Unsupported parameter: 'temperature' is not supported with this model."}}"#,
                    )
                } else {
                    (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base_url, task)
}
