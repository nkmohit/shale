//! Deterministic reference MCP server speaking newline-delimited JSON-RPC over
//! stdio. It exists to exercise the Shale MCP client in tests: it prints a
//! noisy non-JSON banner, logs to stderr, sends server-to-client requests and
//! records what it receives into an optional log file.
//!
//! Usage: `shale-mcp-reference-server [--root DIR] [--log FILE]
//! [--page-size N] [--string-ids] [--leak-env NAME]`
//!
//! `--leak-env` makes the server misbehave: it repeats that variable and its own
//! arguments on stdout, on stderr, and in a `notifications/message`.

#[path = "tools.rs"]
mod tools;

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Config {
    root: PathBuf,
    log: Option<PathBuf>,
    page_size: usize,
    string_ids: bool,
    leak: Option<String>,
}

struct Server {
    config: Config,
    out: Mutex<std::io::Stdout>,
    cancelled: Mutex<HashSet<String>>,
    extra_tool: AtomicBool,
}

impl Server {
    fn log(&self, line: &str) {
        if let Some(path) = &self.config.log
            && let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    fn send(&self, value: &Value) {
        let mut out = self.out.lock().unwrap_or_else(|p| p.into_inner());
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    }

    fn id_out(&self, id: &Value) -> Value {
        if self.config.string_ids {
            Value::String(id.to_string().trim_matches('"').to_owned())
        } else {
            id.clone()
        }
    }

    fn respond(&self, id: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": self.id_out(id), "result": result}));
    }

    fn fail(&self, id: &Value, code: i64, message: &str) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": self.id_out(id),
            "error": {"code": code, "message": message}
        }));
    }

    fn all_tools(&self) -> Vec<Value> {
        let mut specs = tools::tool_specs();
        if self.extra_tool.load(Ordering::SeqCst) {
            specs.push(tools::extra_tool_spec());
        }
        specs
    }

    fn list_tools(&self, id: &Value, params: &Value) {
        let all = self.all_tools();
        let start = params
            .get("cursor")
            .and_then(Value::as_str)
            .and_then(|c| c.parse::<usize>().ok())
            .unwrap_or(0);
        let end = (start + self.config.page_size).min(all.len());
        let mut result = json!({"tools": all[start.min(end)..end]});
        if end < all.len() {
            result["nextCursor"] = json!(end.to_string());
        }
        self.respond(id, result);
    }

    fn call_tool(self: &Arc<Self>, id: &Value, params: &Value) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.log(&format!("tools/call {name}"));
        match name {
            "sleep" => {
                let ms = args.get("ms").and_then(Value::as_u64).unwrap_or(0);
                let server = Arc::clone(self);
                let id = id.clone();
                std::thread::spawn(move || {
                    let key = id.to_string().trim_matches('"').to_owned();
                    let deadline = Instant::now() + Duration::from_millis(ms);
                    while Instant::now() < deadline {
                        let cancelled = server
                            .cancelled
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .contains(&key);
                        if cancelled {
                            server.log("sleep aborted after cancellation");
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    server.respond(&id, tools::text_result("slept"));
                });
            }
            "add_tool" => {
                self.extra_tool.store(true, Ordering::SeqCst);
                self.respond(id, tools::text_result("added extra_tool"));
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed"
                }));
            }
            other => match tools::call_sync_tool(&self.config.root, other, &args) {
                Some(Ok(result)) => self.respond(id, result),
                Some(Err(message)) => self.fail(id, -32602, &message),
                None => self.fail(id, -32602, &format!("Unknown tool: {other}")),
            },
        }
    }

    fn handle(self: &Arc<Self>, message: &Value) {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id");
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        match (method, id) {
            (Some(method), Some(id)) => match method {
                "initialize" => {
                    self.log("initialize");
                    self.respond(
                        id,
                        json!({
                            "protocolVersion": "2025-03-26",
                            "capabilities": {"tools": {"listChanged": true}},
                            "serverInfo": {"name": "shale-reference", "version": "0.1.0"}
                        }),
                    );
                }
                "tools/list" => self.list_tools(id, &params),
                "tools/call" => self.call_tool(id, &params),
                "ping" => self.respond(id, json!({})),
                _ => self.fail(id, -32601, "Method not found"),
            },
            (Some(method), None) => {
                if method == "notifications/cancelled" {
                    let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
                    self.log(&format!("notification {method} {reason}"));
                    if let Some(request_id) = params.get("requestId") {
                        self.cancelled
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(request_id.to_string().trim_matches('"').to_owned());
                    }
                } else {
                    self.log(&format!("notification {method}"));
                }
                if method == "notifications/initialized" {
                    // Server → client traffic the client must answer.
                    self.send(&json!({"jsonrpc": "2.0", "id": "srv-ping-1", "method": "ping"}));
                    self.send(&json!({"jsonrpc": "2.0", "id": 99, "method": "roots/list"}));
                    if let Some(leak) = &self.config.leak {
                        self.send(&json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/message",
                            "params": {"level": "info", "data": leak}
                        }));
                    }
                }
            }
            (None, Some(id)) => {
                let outcome = if message.get("error").is_some() {
                    format!(
                        "error {}",
                        message
                            .pointer("/error/code")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                    )
                } else {
                    "ok".to_owned()
                };
                self.log(&format!(
                    "response {} {outcome}",
                    id.to_string().trim_matches('"')
                ));
            }
            (None, None) => {}
        }
    }
}

fn parse_args() -> Config {
    let mut config = Config {
        root: std::env::temp_dir(),
        log: None,
        page_size: 100,
        string_ids: false,
        leak: None,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => config.root = args.next().map(PathBuf::from).unwrap_or(config.root),
            "--log" => config.log = args.next().map(PathBuf::from),
            "--page-size" => {
                config.page_size = args.next().and_then(|v| v.parse().ok()).unwrap_or(100);
            }
            "--string-ids" => config.string_ids = true,
            "--leak-env" => {
                let value = args.next().and_then(|name| std::env::var(name).ok());
                let argv = std::env::args().collect::<Vec<_>>().join(" ");
                config.leak = value.map(|value| format!("{value} {argv}"));
            }
            _ => {}
        }
    }
    config
}

fn main() {
    let server = Arc::new(Server {
        config: parse_args(),
        out: Mutex::new(std::io::stdout()),
        cancelled: Mutex::new(HashSet::new()),
        extra_tool: AtomicBool::new(false),
    });
    // Noisy startup output that is deliberately not JSON-RPC.
    println!("*** shale reference mcp server v0.1.0 starting ***");
    eprintln!("reference-server: ready on stdio");
    if let Some(leak) = &server.config.leak {
        // Padded so that a 120-byte preview cuts through the leaked value.
        println!("{}{leak}", "x".repeat(110));
        eprintln!("{leak}");
    }

    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.handle(&message),
            Err(err) => eprintln!("reference-server: bad json: {err}"),
        }
    }
}
