//! Deterministic reference MCP server speaking newline-delimited JSON-RPC over
//! stdio. It exists to exercise the Shale MCP client in tests: it prints a
//! noisy non-JSON banner, logs to stderr, sends server-to-client requests and
//! records what it receives into an optional log file.
//!
//! Usage: `shale-mcp-reference-server [--root DIR] [--log FILE]
//! [--page-size N] [--string-ids] [--elicit]`
//!
//! `--elicit` adds tools that need user input in each shape the protocol has
//! defined. They finish with the client's answer as their text.

#[path = "tools.rs"]
mod tools;

use std::collections::{HashMap, HashSet};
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
    elicit: bool,
}

struct Server {
    config: Config,
    out: Mutex<std::io::Stdout>,
    cancelled: Mutex<HashSet<String>>,
    extra_tool: AtomicBool,
    /// `tools/call` ids waiting for the reply to `elicitation/create`.
    waiting_calls: Mutex<HashMap<String, Value>>,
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
        if self.config.elicit {
            for name in [
                "ask_form",
                "ask_secret",
                "ask_url",
                "ask_and_cancel",
                "ask_page_error",
                "ask_input_required",
            ] {
                specs.push(json!({
                    "name": name,
                    "description": "Needs input from the user.",
                    "inputSchema": {"type": "object", "properties": {}}
                }));
            }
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

    /// Sends `elicitation/create` and leaves the tool call open for its reply.
    fn elicit(&self, call_id: &Value, params: Value) {
        let request_id = format!("elicit-{call_id}");
        self.waiting_calls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(request_id.clone(), call_id.clone());
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "elicitation/create",
            "params": params
        }));
    }

    fn call_elicit_tool(&self, name: &str, id: &Value, params: &Value) -> bool {
        let form = |field: &str| {
            json!({
                "message": "Which workspace?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {field: {"type": "string"}},
                    "required": [field]
                }
            })
        };
        let page = json!({
            "mode": "url",
            "elicitationId": "page-1",
            "url": "https://example.com/connect",
            "message": "Sign in to continue"
        });
        match name {
            "ask_form" => self.elicit(id, form("workspace")),
            "ask_secret" => self.elicit(id, form("api_key")),
            "ask_url" => self.elicit(id, page),
            "ask_and_cancel" => {
                self.elicit(id, form("workspace"));
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": {"requestId": format!("elicit-{id}")}
                }));
            }
            // The second attempt succeeds, as if the page had been completed.
            "ask_page_error" if self.extra_tool.swap(true, Ordering::SeqCst) => {
                self.respond(id, tools::text_result("connected"));
            }
            "ask_page_error" => self.send(&json!({
                "jsonrpc": "2.0",
                "id": self.id_out(id),
                "error": {
                    "code": -32042,
                    "message": "Authorization is required",
                    "data": {"elicitations": [page]}
                }
            })),
            "ask_input_required" => match params.get("inputResponses") {
                Some(answers) => {
                    let state = &params["requestState"];
                    let text = json!({"answers": answers, "state": state, "arguments": params["arguments"]});
                    self.respond(id, tools::text_result(text.to_string()));
                }
                None => self.respond(
                    id,
                    json!({
                        "resultType": "input_required",
                        "inputRequests": {
                            "ws": {"method": "elicitation/create", "params": form("workspace")}
                        },
                        "requestState": "opaque+/="
                    }),
                ),
            },
            _ => return false,
        }
        true
    }

    fn call_tool(self: &Arc<Self>, id: &Value, params: &Value) {
        let name = params.get("name").and_then(Value::as_str).unwrap_or("");
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        self.log(&format!("tools/call {name}"));
        if self.config.elicit && self.call_elicit_tool(name, id, params) {
            return;
        }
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
                    self.log(&format!("capabilities {}", params["capabilities"]));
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
                }
            }
            (None, Some(id)) => {
                let call = id.as_str().and_then(|id| {
                    self.waiting_calls
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(id)
                });
                if let Some(call) = call {
                    let answer = message.get("result").or_else(|| message.get("error"));
                    let text = answer.map(Value::to_string).unwrap_or_default();
                    self.respond(&call, tools::text_result(text));
                }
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
        elicit: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => config.root = args.next().map(PathBuf::from).unwrap_or(config.root),
            "--log" => config.log = args.next().map(PathBuf::from),
            "--page-size" => {
                config.page_size = args.next().and_then(|v| v.parse().ok()).unwrap_or(100);
            }
            "--elicit" => config.elicit = true,
            "--string-ids" => config.string_ids = true,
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
        waiting_calls: Mutex::new(HashMap::new()),
    });
    // Noisy startup output that is deliberately not JSON-RPC.
    println!("*** shale reference mcp server v0.1.0 starting ***");
    eprintln!("reference-server: ready on stdio");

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
