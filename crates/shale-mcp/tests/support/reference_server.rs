//! Deterministic reference MCP server speaking newline-delimited JSON-RPC over
//! stdio. It exists to exercise the Shale MCP client in tests: it prints a
//! noisy non-JSON banner, logs to stderr, sends server-to-client requests and
//! records what it receives into an optional log file.
//!
//! Usage: `shale-mcp-reference-server [--root DIR] [--log FILE]
//! [--page-size N] [--string-ids] [--era legacy|modern|dual]
//! [--versions A,B] [--on-probe error|silent|exit] [--startup-delay-ms N]
//! [--omit-result-type] [--refuse-newer-versions list|text|other] [--leak-env NAME]`
//!
//! `--era` selects which protocol eras the server implements, and `--versions`
//! the list a modern or dual-era server advertises. `--on-probe` selects how a
//! legacy server reacts to a request that arrives before `initialize`.
//! `--refuse-newer-versions` answers `initialize` for anything newer than
//! `2025-03-26` with an error: one that lists the supported versions, one that
//! only says so, or one that has nothing to do with the version.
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Era {
    Legacy,
    Modern,
    Dual,
}

const PROTOCOL_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SUBSCRIPTION_ID_KEY: &str = "io.modelcontextprotocol/subscriptionId";

struct Config {
    era: Era,
    versions: Vec<String>,
    on_probe: String,
    startup_delay: Duration,
    omit_result_type: bool,
    refuse_newer_versions: Option<String>,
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
    initialized: AtomicBool,
    /// Id of the open `subscriptions/listen` request.
    subscription: Mutex<Option<Value>>,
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

    fn respond(&self, id: &Value, mut result: Value) {
        if self.config.era != Era::Legacy
            && !self.config.omit_result_type
            && result.get("resultType").is_none()
        {
            result["resultType"] = json!("complete");
        }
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
        if self.config.era != Era::Legacy {
            for name in [
                "needs_state",
                "needs_input",
                "loops_forever",
                "end_subscription",
            ] {
                specs.push(json!({
                    "name": name,
                    "description": "Exercises behavior specific to modern servers.",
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
            "needs_state" if params.get("requestState") == Some(&json!("opaque")) => {
                self.respond(id, tools::text_result("state echoed"));
            }
            "needs_state" | "loops_forever" => self.respond(
                id,
                json!({"resultType": "input_required", "requestState": "opaque"}),
            ),
            "needs_input" => self.respond(
                id,
                json!({
                    "resultType": "input_required",
                    "inputRequests": {"who": {"method": "elicitation/create", "params": {}}},
                    "requestState": "opaque"
                }),
            ),
            // Adds a tool without announcing it, then ends the subscription in
            // the way `args.how` selects. Only a client that subscribes again
            // and rereads the list can find the tool.
            "end_subscription" => {
                self.extra_tool.store(true, Ordering::SeqCst);
                self.respond(id, tools::text_result("ended"));
                let Some(subscription) = self.subscription.lock().unwrap().take() else {
                    return;
                };
                if args["how"] == "response" {
                    let meta = json!({SUBSCRIPTION_ID_KEY: subscription});
                    self.respond(&subscription, json!({"_meta": meta}));
                } else {
                    self.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/cancelled",
                        "params": {"requestId": subscription}
                    }));
                }
            }
            "add_tool" => {
                self.extra_tool.store(true, Ordering::SeqCst);
                self.respond(id, tools::text_result("added extra_tool"));
                if self.config.era == Era::Legacy {
                    self.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed"
                    }));
                } else if let Some(subscription) = &*self.subscription.lock().unwrap() {
                    // Modern servers must not notify clients that did not ask.
                    self.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/tools/list_changed",
                        "params": {"_meta": {SUBSCRIPTION_ID_KEY: subscription}}
                    }));
                }
            }
            other => match tools::call_sync_tool(&self.config.root, other, &args) {
                Some(Ok(result)) => self.respond(id, result),
                Some(Err(message)) => self.fail(id, -32602, &message),
                None => self.fail(id, -32602, &format!("Unknown tool: {other}")),
            },
        }
    }

    /// Applies the era rules to a request. Returns `false` once the request has
    /// been answered or deliberately ignored.
    fn admit(&self, method: &str, id: &Value, params: &Value) -> bool {
        let meta = params.get("_meta");
        let declared = meta
            .and_then(|m| m.get(PROTOCOL_VERSION_KEY))
            .and_then(Value::as_str);
        if self.config.era == Era::Legacy {
            if method == "initialize" || self.initialized.load(Ordering::SeqCst) {
                return true;
            }
            self.log(&format!("request before initialize: {method}"));
            match self.config.on_probe.as_str() {
                "silent" => {}
                "exit" => std::process::exit(1),
                _ => self.fail(id, -32602, "Received request before initialization"),
            }
            return false;
        }
        let Some(version) = declared else {
            if self.config.era == Era::Dual {
                return true;
            }
            self.log(&format!("rejected legacy {method}"));
            self.fail(id, -32601, "Method not found");
            return false;
        };
        self.log(&format!("modern {method} {version}"));
        if !self.config.versions.iter().any(|v| v == version) {
            self.send(&json!({
                "jsonrpc": "2.0",
                "id": self.id_out(id),
                "error": {
                    "code": -32022,
                    "message": "Unsupported protocol version",
                    "data": {"supported": self.config.versions, "requested": version}
                }
            }));
            return false;
        }
        if !meta.is_some_and(|m| m.get(CAPABILITIES_KEY).is_some_and(Value::is_object)) {
            self.fail(id, -32602, "missing client capabilities");
            return false;
        }
        true
    }

    /// Returns whether `initialize` was answered with an error.
    fn refuse_version(&self, id: &Value, params: &Value) -> bool {
        let Some(how) = self.config.refuse_newer_versions.as_deref() else {
            return false;
        };
        let requested = params["protocolVersion"].as_str().unwrap_or("-");
        if requested <= "2025-03-26" {
            return false;
        }
        self.log(&format!("refused version {requested}"));
        let error = match how {
            "list" => json!({
                "code": -32602,
                "message": "Unsupported protocol version",
                "data": {"supported": ["2024-11-05"], "requested": requested}
            }),
            "text" => json!({"code": -32602, "message": "Unsupported protocol version"}),
            _ => json!({"code": -32603, "message": "database is locked"}),
        };
        self.send(&json!({"jsonrpc": "2.0", "id": self.id_out(id), "error": error}));
        true
    }

    fn handle(self: &Arc<Self>, message: &Value) {
        let method = message.get("method").and_then(Value::as_str);
        let id = message.get("id");
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        match (method, id) {
            (Some(method), Some(id)) if !self.admit(method, id, &params) => {}
            (Some(method), Some(id)) => match method {
                "server/discover" if self.config.era != Era::Legacy => self.respond(
                    id,
                    json!({
                        "supportedVersions": self.config.versions,
                        "capabilities": {"tools": {"listChanged": true}},
                        "_meta": {
                            "io.modelcontextprotocol/serverInfo":
                                {"name": "shale-reference-modern", "version": "0.1.0"}
                        },
                        "ttlMs": 0,
                        "cacheScope": "private"
                    }),
                ),
                "subscriptions/listen" if self.config.era != Era::Legacy => {
                    *self.subscription.lock().unwrap() = Some(id.clone());
                    self.send(&json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/subscriptions/acknowledged",
                        "params": {
                            "_meta": {SUBSCRIPTION_ID_KEY: id},
                            "notifications": params["notifications"]
                        }
                    }));
                }
                "initialize" if self.refuse_version(id, &params) => {}
                "initialize" => {
                    self.initialized.store(true, Ordering::SeqCst);
                    self.log("initialize");
                    self.log(&format!(
                        "requested version {}",
                        params["protocolVersion"].as_str().unwrap_or("-")
                    ));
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
        era: Era::Legacy,
        versions: vec!["2026-07-28".to_owned()],
        on_probe: "error".to_owned(),
        startup_delay: Duration::ZERO,
        omit_result_type: false,
        refuse_newer_versions: None,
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
            "--era" => {
                config.era = match args.next().as_deref() {
                    Some("modern") => Era::Modern,
                    Some("dual") => Era::Dual,
                    _ => Era::Legacy,
                };
            }
            "--versions" => {
                config.versions = args
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::to_owned)
                    .collect();
            }
            "--on-probe" => config.on_probe = args.next().unwrap_or_default(),
            "--startup-delay-ms" => {
                let ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                config.startup_delay = Duration::from_millis(ms);
            }
            "--refuse-newer-versions" => config.refuse_newer_versions = args.next(),
            "--omit-result-type" => config.omit_result_type = true,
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
        initialized: AtomicBool::new(false),
        subscription: Mutex::new(None),
    });
    std::thread::sleep(server.config.startup_delay);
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
