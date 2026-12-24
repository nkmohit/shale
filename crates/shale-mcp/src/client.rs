//! MCP client: handshake, tool discovery and `tools/call` over any transport.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::{
    MAX_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpToolAnnotations, McpToolSpec, McpTransport,
    ToolCallOutput, USER_CANCELLED_REASON,
};
use tokio::sync::{Notify, watch};

use crate::error::{McpError, McpResult};
use crate::http::HttpTransport;
use crate::jsonrpc::{MAX_JSON_DEPTH, exceeds_json_depth};
use crate::output::{error_output, format_tool_result, mark_schema_mismatch, truncate_utf8};
use crate::output_schema::{SchemaCheck, check_structured_content};
use crate::stdio::StdioTransport;
use crate::transport::{
    TOOLS_LIST_CHANGED_METHOD, TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEvent,
    TransportEventReceiver, transport_event_channel,
};

/// Protocol revision requested during `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-03-26";
/// Protocol revisions the client can speak.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

const MAX_LIST_PAGES: usize = 100;
/// Maximum number of unique tools retained from a single MCP server.
pub const MAX_TOOLS: usize = 500;
/// Maximum byte length accepted for a single tool name.
pub const MAX_TOOL_NAME_BYTES: usize = 256;
/// Maximum byte length retained for a single tool description.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 8 * 1024;
/// Maximum byte length retained for a tool title.
pub const MAX_TOOL_TITLE_BYTES: usize = 256;
/// Maximum serialized byte size accepted for a single tool's `inputSchema` or
/// `outputSchema`.
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
/// Maximum aggregate byte size of tool names, titles, descriptions, and schemas retained per server.
pub const MAX_TOTAL_TOOL_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_CURSOR_BYTES: usize = 4096;
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);
/// Default coalescing debounce window applied to `notifications/tools/list_changed`.
pub const DEFAULT_LIST_CHANGED_DEBOUNCE: Duration = Duration::from_millis(150);

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && !name.trim().is_empty()
        && !name.chars().any(char::is_control)
}

/// Characters that paint nothing or reorder surrounding text.
fn is_invisible_or_bidi(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Reduces a server-provided title to one short line of visible text, or `None`
/// when nothing is left.
fn sanitize_title(raw: &str) -> Option<String> {
    let mut title = String::new();
    for ch in raw.chars() {
        if is_invisible_or_bidi(ch) {
            continue;
        }
        if ch.is_whitespace() || ch.is_control() {
            // Collapse runs, so padding cannot push text out of view.
            if !title.is_empty() && !title.ends_with(' ') {
                title.push(' ');
            }
            continue;
        }
        if title.len() + ch.len_utf8() > MAX_TOOL_TITLE_BYTES {
            break;
        }
        title.push(ch);
    }
    let title = title.trim_end();
    (!title.is_empty()).then(|| title.to_owned())
}

/// Reads `annotations`, ignoring unknown keys and values of the wrong type.
/// Returns `None` when nothing usable remains.
fn parse_annotations(raw: &Value) -> Option<McpToolAnnotations> {
    let hint = |key: &str| raw.get(key).and_then(Value::as_bool);
    let annotations = McpToolAnnotations {
        title: raw
            .get("title")
            .and_then(Value::as_str)
            .and_then(sanitize_title),
        read_only_hint: hint("readOnlyHint"),
        destructive_hint: hint("destructiveHint"),
        idempotent_hint: hint("idempotentHint"),
        open_world_hint: hint("openWorldHint"),
    };
    (annotations != McpToolAnnotations::default()).then_some(annotations)
}

/// Sends `notifications/cancelled` if dropped while still armed.
///
/// Used so abandoning an in-flight JSON-RPC request (Stop drops the
/// `tools/call` future) tells the server to stop. The guard is disarmed when
/// the request completes or times out, so those paths keep their own reason.
struct CancelNotifyOnDrop {
    transport: Arc<dyn Transport>,
    id: u64,
    reason: &'static str,
    armed: bool,
}

impl CancelNotifyOnDrop {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelNotifyOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let transport = Arc::clone(&self.transport);
        let id = self.id;
        let reason = self.reason;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let _task = handle.spawn(async move {
            let params = json!({"requestId": id, "reason": reason});
            let _ = tokio::time::timeout(
                CANCEL_NOTIFY_TIMEOUT,
                transport.notify("notifications/cancelled", Some(params)),
            )
            .await;
        });
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Timeouts and coalescing parameters applied to protocol requests made by the client itself.
#[derive(Debug, Clone, Copy)]
pub struct ClientOptions {
    pub initialize_timeout: Duration,
    pub list_timeout: Duration,
    pub list_changed_debounce: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            initialize_timeout: Duration::from_secs(10),
            list_timeout: Duration::from_secs(10),
            list_changed_debounce: DEFAULT_LIST_CHANGED_DEBOUNCE,
        }
    }
}

/// Transport health classification returned alongside a tool call output.
#[derive(Debug, Clone)]
pub(crate) enum CallHealth {
    Healthy,
    TransientFailure(String),
    FatalFailure(String),
}

#[derive(Default)]
struct ClientState {
    tools: Vec<McpToolSpec>,
    closed: Option<String>,
    protocol_version: Option<String>,
    server_name: Option<String>,
    supports_tools: bool,
}

const MAX_PROGRESS_EXTENDED_TIMEOUT: Duration = Duration::from_secs(MAX_MCP_TOOL_TIMEOUT_SECS);

/// Removes a request's progress notifier when the in-flight request completes,
/// times out, or is cancelled on drop.
struct ProgressWaiterGuard<'a> {
    notifiers: &'a Mutex<HashMap<u64, Arc<Notify>>>,
    id: u64,
}

impl Drop for ProgressWaiterGuard<'_> {
    fn drop(&mut self) {
        lock(self.notifiers).remove(&self.id);
    }
}

/// A connected MCP server.
pub struct McpClient {
    server_id: String,
    transport: Arc<dyn Transport>,
    next_id: AtomicU64,
    options: ClientOptions,
    state: Mutex<ClientState>,
    progress_notifiers: Mutex<HashMap<u64, Arc<Notify>>>,
    session_generation: AtomicU64,
    reinit: tokio::sync::Mutex<()>,
    changes: watch::Sender<u64>,
}

impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("McpClient")
            .field("server_id", &self.server_id)
            .field("protocol_version", &state.protocol_version)
            .field("server_name", &state.server_name)
            .field("tool_count", &state.tools.len())
            .field("closed", &state.closed.is_some())
            .finish()
    }
}

impl McpClient {
    /// Connects to the server described by `config` and completes the handshake.
    pub async fn connect(config: &McpServerConfig, options: ClientOptions) -> McpResult<Arc<Self>> {
        let (events_tx, events_rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport: Arc<dyn Transport> = match &config.transport {
            McpTransport::Stdio { command, args, env } => {
                StdioTransport::spawn(command, args, env, events_tx)?
            }
            McpTransport::Http { url, headers } => {
                Arc::new(HttpTransport::new(url, headers, events_tx)?)
            }
        };
        Self::from_transport(config.id.clone(), transport, events_rx, options).await
    }

    /// Completes the handshake over an already-constructed transport.
    pub async fn from_transport(
        server_id: String,
        transport: Arc<dyn Transport>,
        events: TransportEventReceiver,
        options: ClientOptions,
    ) -> McpResult<Arc<Self>> {
        let (changes, _) = watch::channel(0);
        let client = Arc::new(Self {
            server_id,
            transport,
            next_id: AtomicU64::new(1),
            options,
            state: Mutex::new(ClientState::default()),
            progress_notifiers: Mutex::new(HashMap::new()),
            session_generation: AtomicU64::new(0),
            reinit: tokio::sync::Mutex::new(()),
            changes,
        });
        let setup = async {
            client.handshake().await?;
            if lock(&client.state).supports_tools {
                client.refresh_tools().await?;
            }
            McpResult::Ok(())
        };
        if let Err(err) = setup.await {
            let mut message = err.to_string();
            let diagnostics = client.transport.diagnostics();
            if let Some(last) = diagnostics.last() {
                message = format!("{message} (server stderr: {last})");
            }
            client.transport.shutdown().await;
            return Err(match err {
                McpError::UnsupportedVersion(_) | McpError::Unauthorized => err,
                McpError::Spawn { .. } | McpError::InvalidConfig(_) => err,
                _ => McpError::Protocol(message),
            });
        }
        tokio::spawn(event_loop(
            Arc::downgrade(&client),
            events,
            options.list_changed_debounce,
        ));
        Ok(client)
    }

    /// Identifier of the configured server.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// Negotiated protocol version.
    #[must_use]
    pub fn protocol_version(&self) -> Option<String> {
        lock(&self.state).protocol_version.clone()
    }

    /// Name the server reported in `serverInfo`.
    #[must_use]
    pub fn server_name(&self) -> Option<String> {
        lock(&self.state).server_name.clone()
    }

    /// Snapshot of the discovered tools.
    #[must_use]
    pub fn tools(&self) -> Vec<McpToolSpec> {
        lock(&self.state).tools.clone()
    }

    /// Whether the server currently exposes a tool with this exact name.
    #[must_use]
    pub fn has_tool(&self, name: &str) -> bool {
        lock(&self.state).tools.iter().any(|t| t.name == name)
    }

    /// Reason the connection closed, if it did.
    #[must_use]
    pub fn closed_reason(&self) -> Option<String> {
        lock(&self.state).closed.clone()
    }

    /// Recent transport diagnostics (stderr tail for stdio servers).
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> {
        self.transport.diagnostics()
    }

    /// Receiver bumped whenever tools change or the connection closes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn bump(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    fn notify_progress(&self, token: u64) {
        let notifier = lock(&self.progress_notifiers).get(&token).cloned();
        if let Some(notify) = notifier {
            notify.notify_one();
        }
    }

    async fn handshake(&self) -> McpResult<()> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "shale", "version": env!("CARGO_PKG_VERSION")},
        });
        let result = self
            .request_once(
                "initialize",
                Some(params),
                self.options.initialize_timeout,
                false,
                false,
            )
            .await?;
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&version.as_str()) {
            return Err(McpError::UnsupportedVersion(version));
        }
        self.transport.set_protocol_version(&version);
        self.transport
            .notify("notifications/initialized", None)
            .await?;
        let mut state = lock(&self.state);
        state.protocol_version = Some(version);
        state.server_name = result
            .pointer("/serverInfo/name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        state.supports_tools = result
            .pointer("/capabilities/tools")
            .is_some_and(Value::is_object);
        Ok(())
    }

    /// Sends one request without session recovery.
    ///
    /// Dropping this future while a cancellable request is in flight sends
    /// `notifications/cancelled` with reason [`USER_CANCELLED_REASON`]. A
    /// timeout still sends reason `"timeout"` and does not also emit the
    /// user-cancel notification.
    ///
    /// When `track_progress` is `true`, a `_meta.progressToken` matching the
    /// JSON-RPC request id is attached and each matching `notifications/progress`
    /// resets the inactivity deadline up to [`MAX_PROGRESS_EXTENDED_TIMEOUT`].
    async fn request_once(
        &self,
        method: &str,
        mut params: Option<Value>,
        timeout: Duration,
        cancellable: bool,
        track_progress: bool,
    ) -> McpResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut cancel_on_drop = cancellable.then(|| CancelNotifyOnDrop {
            transport: Arc::clone(&self.transport),
            id,
            reason: USER_CANCELLED_REASON,
            armed: true,
        });

        let outcome = if track_progress {
            if let Some(Value::Object(ref mut map)) = params {
                match map.get_mut("_meta") {
                    Some(Value::Object(meta)) => {
                        meta.entry("progressToken").or_insert_with(|| json!(id));
                    }
                    _ => {
                        map.insert("_meta".to_owned(), json!({ "progressToken": id }));
                    }
                }
            }
            let progress_notify = Arc::new(Notify::new());
            lock(&self.progress_notifiers).insert(id, Arc::clone(&progress_notify));
            let _progress_guard = ProgressWaiterGuard {
                notifiers: &self.progress_notifiers,
                id,
            };
            let hard_deadline =
                tokio::time::Instant::now() + MAX_PROGRESS_EXTENDED_TIMEOUT.max(timeout);
            let mut req_fut = self.transport.request(id, method, params);
            let mut deadline = Box::pin(tokio::time::sleep(timeout));
            let mut at_cap = deadline.deadline() >= hard_deadline;
            loop {
                tokio::select! {
                    result = &mut req_fut => break Ok(result),
                    () = &mut deadline => break Err(()),
                    () = progress_notify.notified(), if !at_cap => {
                        let next = (tokio::time::Instant::now() + timeout).min(hard_deadline);
                        if next >= hard_deadline {
                            at_cap = true;
                        }
                        deadline.as_mut().reset(next);
                    }
                }
            }
        } else {
            tokio::time::timeout(timeout, self.transport.request(id, method, params))
                .await
                .map_err(|_| ())
        };

        match outcome {
            Ok(result) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                result
            }
            Err(()) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if cancellable {
                    let params = json!({"requestId": id, "reason": "timeout"});
                    let _ = tokio::time::timeout(
                        CANCEL_NOTIFY_TIMEOUT,
                        self.transport
                            .notify("notifications/cancelled", Some(params)),
                    )
                    .await;
                }
                Err(McpError::Timeout(timeout))
            }
        }
    }

    /// Sends a request, transparently re-initializing once if an HTTP
    /// session expired.
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        track_progress: bool,
    ) -> McpResult<Value> {
        let generation = self.session_generation.load(Ordering::Acquire);
        match self
            .request_once(method, params.clone(), timeout, true, track_progress)
            .await
        {
            Err(McpError::SessionExpired) => {
                self.reinitialize(generation).await?;
                self.request_once(method, params, timeout, true, track_progress)
                    .await
            }
            other => other,
        }
    }

    async fn reinitialize(&self, observed_generation: u64) -> McpResult<()> {
        let _guard = self.reinit.lock().await;
        if self.session_generation.load(Ordering::Acquire) != observed_generation {
            return Ok(()); // another task already re-established the session
        }
        tracing::debug!(server = %self.server_id, "mcp session expired; re-initializing");
        self.handshake().await?;
        self.session_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Lists every tool, following pagination, and replaces the cached list.
    pub async fn refresh_tools(&self) -> McpResult<Vec<McpToolSpec>> {
        let mut tools: Vec<McpToolSpec> = Vec::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut total_metadata_bytes: usize = 0;
        // Index in `tools` and size of every output schema kept so far. They only
        // use what the tools themselves leave of the total limit.
        let mut kept_output_schemas: Vec<(usize, usize)> = Vec::new();
        let mut output_schema_bytes: usize = 0;
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let result = self
                .request(
                    "tools/list",
                    Some(params.unwrap_or_else(|| json!({}))),
                    self.options.list_timeout,
                    false,
                )
                .await?;
            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| McpError::Protocol("tools/list result has no `tools`".into()))?;
            let mut cap_reached = false;
            for raw in page {
                let Some(name) = raw.get("name").and_then(Value::as_str) else {
                    continue;
                };
                if !is_valid_tool_name(name) {
                    tracing::warn!(
                        server = %self.server_id,
                        "skipping mcp tool with empty, oversized, or control-character name"
                    );
                    continue;
                }
                if seen_names.contains(name) {
                    tracing::debug!(
                        server = %self.server_id,
                        tool = %name,
                        "skipping duplicate mcp tool name"
                    );
                    continue;
                }
                let raw_desc = raw.get("description").and_then(Value::as_str).unwrap_or("");
                let description = truncate_utf8(raw_desc, MAX_TOOL_DESCRIPTION_BYTES);
                let input_schema = raw
                    .get("inputSchema")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                if exceeds_json_depth(&input_schema, MAX_JSON_DEPTH) {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %name,
                        "skipping mcp tool with excessively nested inputSchema"
                    );
                    continue;
                }
                let schema_bytes =
                    serde_json::to_vec(&input_schema).map_or(usize::MAX, |bytes| bytes.len());
                if schema_bytes > MAX_TOOL_SCHEMA_BYTES {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %name,
                        bytes = schema_bytes,
                        limit = MAX_TOOL_SCHEMA_BYTES,
                        "skipping mcp tool with oversized inputSchema"
                    );
                    continue;
                }
                let title = raw
                    .get("title")
                    .and_then(Value::as_str)
                    .and_then(sanitize_title);
                let annotations = raw.get("annotations").and_then(parse_annotations);
                // Unlike `inputSchema`, a tool stays usable without its output
                // schema, so an unacceptable one is dropped on its own.
                let output_schema =
                    raw.get("outputSchema")
                        .filter(|v| v.is_object())
                        .and_then(|schema| {
                            let bytes = if exceeds_json_depth(schema, MAX_JSON_DEPTH) {
                                usize::MAX
                            } else {
                                serde_json::to_vec(schema).map_or(usize::MAX, |bytes| bytes.len())
                            };
                            if bytes > MAX_TOOL_SCHEMA_BYTES {
                                tracing::warn!(
                                    server = %self.server_id,
                                    tool = %name,
                                    limit = MAX_TOOL_SCHEMA_BYTES,
                                    "ignoring oversized or excessively nested mcp outputSchema; \
                                     structured results of this tool are not validated"
                                );
                                return None;
                            }
                            Some((schema.clone(), bytes))
                        });
                let title_bytes = title.as_ref().map_or(0, String::len)
                    + annotations
                        .as_ref()
                        .and_then(|a| a.title.as_ref())
                        .map_or(0, String::len);
                let entry_bytes = name
                    .len()
                    .saturating_add(description.len())
                    .saturating_add(schema_bytes)
                    .saturating_add(title_bytes);
                if total_metadata_bytes.saturating_add(entry_bytes) > MAX_TOTAL_TOOL_METADATA_BYTES
                {
                    tracing::warn!(
                        server = %self.server_id,
                        limit = MAX_TOTAL_TOOL_METADATA_BYTES,
                        "mcp tools/list reached aggregate metadata byte cap; truncating list"
                    );
                    cap_reached = true;
                    break;
                }
                seen_names.insert(name.to_owned());
                total_metadata_bytes = total_metadata_bytes.saturating_add(entry_bytes);
                if let Some((_, bytes)) = &output_schema {
                    kept_output_schemas.push((tools.len(), *bytes));
                    output_schema_bytes = output_schema_bytes.saturating_add(*bytes);
                }
                tools.push(McpToolSpec {
                    server_id: self.server_id.clone(),
                    name: name.to_owned(),
                    description,
                    input_schema,
                    title,
                    annotations,
                    output_schema: output_schema.map(|(schema, _)| schema),
                });
                // Over the limit, output schemas go first, the newest before the
                // others. They must never cost the user a tool.
                while total_metadata_bytes.saturating_add(output_schema_bytes)
                    > MAX_TOTAL_TOOL_METADATA_BYTES
                    && let Some((index, bytes)) = kept_output_schemas.pop()
                {
                    tracing::warn!(
                        server = %self.server_id,
                        tool = %tools[index].name,
                        limit = MAX_TOTAL_TOOL_METADATA_BYTES,
                        "ignoring mcp outputSchema: the tool list reached the aggregate \
                         metadata byte cap; structured results of this tool are not validated"
                    );
                    tools[index].output_schema = None;
                    output_schema_bytes -= bytes;
                }
                if tools.len() >= MAX_TOOLS {
                    cap_reached = true;
                    break;
                }
            }
            if cap_reached {
                break;
            }
            let next_cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty() && c.len() <= MAX_CURSOR_BYTES)
                .map(str::to_owned);
            match next_cursor {
                None => break,
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        tracing::warn!(
                            server = %self.server_id,
                            "mcp tools/list returned a repeated nextCursor; stopping pagination"
                        );
                        break;
                    }
                    cursor = Some(next);
                }
            }
        }
        let changed = {
            let mut state = lock(&self.state);
            if state.tools == tools {
                false
            } else {
                state.tools.clone_from(&tools);
                true
            }
        };
        if changed {
            self.bump();
        }
        Ok(tools)
    }

    /// Invokes `tools/call` and classifies transport health for [`crate::McpManager`].
    ///
    /// Restricted to `pub(crate)` so external callers cannot bypass the
    /// approval gate in [`crate::McpManager`]. Failures never surface as `Err`:
    /// they become error outputs so the model can react.
    ///
    /// `output_schema` is the tool's declared `outputSchema`. A successful
    /// result that does not conform to it is marked as an error.
    pub(crate) async fn call_tool_checked(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
        output_schema: Option<&Value>,
    ) -> (ToolCallOutput, CallHealth) {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let params = json!({"name": name, "arguments": arguments});
        match self
            .request("tools/call", Some(params), timeout, true)
            .await
        {
            Ok(result) => {
                let mut output = format_tool_result(&result);
                // A result the tool already reports as failed need not conform.
                if !output.is_error
                    && let Some(schema) = output_schema
                {
                    // Checked on the raw result: `output` drops structured
                    // content that is too large to store. Like there, `null`
                    // means that the tool returned no structured content.
                    let content = result.get("structuredContent").filter(|c| !c.is_null());
                    match check_structured_content(schema, content) {
                        SchemaCheck::Conforms => {}
                        SchemaCheck::Unverified => tracing::warn!(
                            server = %self.server_id,
                            tool = %name,
                            "mcp outputSchema could not be fully evaluated; \
                             structured result was not verified"
                        ),
                        SchemaCheck::Mismatch(reason) => {
                            output = mark_schema_mismatch(output, &reason);
                        }
                    }
                }
                (output, CallHealth::Healthy)
            }
            Err(McpError::Rpc { message, .. }) => (error_output(message), CallHealth::Healthy),
            Err(McpError::Timeout(after)) => {
                let msg = format!("tool call failed: timed out after {}s", after.as_secs_f32());
                (error_output(&msg), CallHealth::TransientFailure(msg))
            }
            Err(
                err @ (McpError::Closed(_)
                | McpError::Unauthorized
                | McpError::UnsupportedVersion(_)
                | McpError::SessionExpired),
            ) => {
                let reason = err.to_string();
                (
                    error_output(format!("tool call failed: {reason}")),
                    CallHealth::FatalFailure(reason),
                )
            }
            Err(other) => {
                let reason = other.to_string();
                (
                    error_output(format!("tool call failed: {reason}")),
                    CallHealth::TransientFailure(reason),
                )
            }
        }
    }

    /// Shuts the transport down and marks the client closed.
    pub async fn close(&self) {
        self.transport.shutdown().await;
        self.mark_closed("disconnected");
    }

    fn mark_closed(&self, reason: &str) {
        {
            let mut state = lock(&self.state);
            if state.closed.is_none() {
                state.closed = Some(reason.to_owned());
            }
        }
        self.bump();
    }
}

type RefreshFuture = Pin<Box<dyn Future<Output = McpResult<Vec<McpToolSpec>>> + Send>>;

async fn event_loop(
    weak_client: std::sync::Weak<McpClient>,
    mut events: TransportEventReceiver,
    debounce: Duration,
) {
    let mut tools_dirty = false;
    let mut debounce_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;
    let mut refresh_fut: Option<RefreshFuture> = None;

    loop {
        if let Some(reason) = events.try_take_closed() {
            drop(refresh_fut);
            if let Some(client) = weak_client.upgrade() {
                client.mark_closed(&reason);
            }
            return;
        }

        tokio::select! {
            maybe_event = events.recv() => {
                let Some(event) = maybe_event else {
                    return;
                };
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                match event {
                    TransportEvent::Closed(reason) => {
                        drop(refresh_fut);
                        client.mark_closed(&reason);
                        return;
                    }
                    TransportEvent::Notification { method, params } => match method.as_str() {
                        TOOLS_LIST_CHANGED_METHOD => {
                            tools_dirty = true;
                            if refresh_fut.is_none() && debounce_sleep.is_none() {
                                debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                            }
                        }
                        "notifications/progress" => {
                            if let Some(token) = params
                                .as_ref()
                                .and_then(|p| p.get("progressToken"))
                                .and_then(|v| {
                                    v.as_u64().or_else(|| {
                                        v.as_str().and_then(|s| s.parse::<u64>().ok())
                                    })
                                })
                            {
                                client.notify_progress(token);
                            }
                        }
                        "notifications/message" => {
                            tracing::debug!(server = %client.server_id, ?params, "mcp server log");
                        }
                        _ => {}
                    },
                }
            }

            () = async {
                if let Some(sleep) = debounce_sleep.as_mut() {
                    sleep.as_mut().await;
                }
            }, if debounce_sleep.is_some() && refresh_fut.is_none() => {
                debounce_sleep = None;
                if !tools_dirty {
                    continue;
                }
                tools_dirty = false;
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                refresh_fut = Some(Box::pin(async move { client.refresh_tools().await }));
            }

            res = async {
                if let Some(fut) = refresh_fut.as_mut() {
                    fut.as_mut().await
                } else {
                    std::future::pending().await
                }
            }, if refresh_fut.is_some() => {
                refresh_fut = None;
                if let Err(err) = res {
                    if let Some(client) = weak_client.upgrade() {
                        tracing::warn!(server = %client.server_id, error = %err, "tool refresh failed");
                    } else {
                        return;
                    }
                }
                if tools_dirty && debounce_sleep.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportEventSender;
    use async_trait::async_trait;

    struct ProgressMockTransport {
        events_tx: TransportEventSender,
        emit_progress: bool,
        ticks: usize,
        tick_delay: Duration,
    }

    #[async_trait]
    impl Transport for ProgressMockTransport {
        async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
            match method {
                "initialize" => Ok(json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "progress-mock" },
                })),
                "tools/list" => Ok(json!({
                    "tools": [{
                        "name": "long_job",
                        "description": "Long running job",
                        "inputSchema": { "type": "object", "properties": {} },
                    }]
                })),
                "tools/call" => {
                    let token = params
                        .as_ref()
                        .and_then(|p| p.pointer("/_meta/progressToken"))
                        .cloned();
                    for step in 1..=self.ticks {
                        tokio::time::sleep(self.tick_delay).await;
                        if self.emit_progress
                            && let Some(ref tok) = token
                        {
                            self.events_tx.send_notification(
                                "notifications/progress".to_owned(),
                                Some(json!({
                                    "progressToken": tok,
                                    "progress": step,
                                    "total": self.ticks,
                                })),
                            );
                        }
                    }
                    Ok(json!({
                        "content": [{ "type": "text", "text": "completed with progress" }],
                        "isError": false,
                    }))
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
    async fn progress_notifications_extend_tool_call_deadline() {
        let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport: Arc<dyn Transport> = Arc::new(ProgressMockTransport {
            events_tx: tx,
            emit_progress: true,
            ticks: 5,
            tick_delay: Duration::from_millis(80),
        });
        let client = McpClient::from_transport(
            "progress-srv".to_owned(),
            transport,
            rx,
            ClientOptions::default(),
        )
        .await
        .expect("connect");

        // Total runtime is ~400ms (> 320ms timeout), while each 80ms progress
        // notification resets the 320ms inactivity deadline with generous
        // scheduling headroom so it succeeds deterministically on busy CI runners.
        let (out, health) = client
            .call_tool_checked("long_job", json!({}), Duration::from_millis(320), None)
            .await;
        assert!(!out.is_error, "expected success, got: {}", out.content);
        assert_eq!(out.content, "completed with progress");
        assert!(matches!(health, CallHealth::Healthy));
        assert!(lock(&client.progress_notifiers).is_empty());

        client.close().await;
    }

    #[tokio::test]
    async fn tool_call_without_progress_times_out_at_configured_duration() {
        let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport: Arc<dyn Transport> = Arc::new(ProgressMockTransport {
            events_tx: tx,
            emit_progress: false,
            ticks: 5,
            tick_delay: Duration::from_millis(100),
        });
        let client = McpClient::from_transport(
            "silent-srv".to_owned(),
            transport,
            rx,
            ClientOptions::default(),
        )
        .await
        .expect("connect");

        let (out, health) = client
            .call_tool_checked("long_job", json!({}), Duration::from_millis(120), None)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
        assert!(matches!(health, CallHealth::TransientFailure(_)));
        assert!(lock(&client.progress_notifiers).is_empty());

        client.close().await;
    }
}
