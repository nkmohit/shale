//! MCP client: era detection, handshake, tool discovery and `tools/call` over
//! any transport.
//!
//! A new server is first sent `server/discover`, which only modern servers
//! understand. Any answer that is not recognizably modern, or no answer, means
//! a legacy server, and the client falls back to `initialize`. The result is
//! kept for the lifetime of the client and rechecked if it stops working.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::{
    MAX_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpToolSpec, McpTransport, ToolCallOutput,
    USER_CANCELLED_REASON,
};
use tokio::sync::{Notify, watch};

use crate::error::{McpError, McpResult};
use crate::http::HttpTransport;
use crate::jsonrpc::{MAX_JSON_DEPTH, exceeds_json_depth};
use crate::mirror::{ToolHeaderBindings, tool_header_bindings};
use crate::output::{error_output, format_tool_result, truncate_utf8};
use crate::protocol::{
    self, Discovery, HEADER_MISMATCH, MODERN_PROTOCOL_VERSIONS, PROTOCOL_VERSION, ResultType,
    SUPPORTED_PROTOCOL_VERSIONS, is_modern_error_code, is_modern_version, newest_modern_version,
    newest_mutual, no_common_version, parse_versions, result_type, with_request_meta,
};
use crate::stdio::StdioTransport;
use crate::subscription::ToolSubscription;
use crate::transport::{
    TOOLS_LIST_CHANGED_METHOD, TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportBinding,
    TransportEvent, TransportEventReceiver, transport_event_channel,
};

const MAX_LIST_PAGES: usize = 100;
/// Maximum number of unique tools retained from a single MCP server.
pub const MAX_TOOLS: usize = 500;
/// Maximum byte length accepted for a single tool name.
pub const MAX_TOOL_NAME_BYTES: usize = 256;
/// Maximum byte length retained for a single tool description.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 8 * 1024;
/// Maximum serialized byte size accepted for a single tool's `inputSchema`.
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
/// Maximum aggregate byte size of tool names, descriptions, and schemas retained per server.
pub const MAX_TOTAL_TOOL_METADATA_BYTES: usize = 2 * 1024 * 1024;
const MAX_CURSOR_BYTES: usize = 4096;
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);
/// Default coalescing debounce window applied to `notifications/tools/list_changed`.
pub const DEFAULT_LIST_CHANGED_DEBOUNCE: Duration = Duration::from_millis(150);
/// Default wait for an answer to the `server/discover` probe. Some legacy
/// servers ignore unknown requests, so this delays their first connection.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// How often one approved call is resent because the server returned an
/// `input_required` result that asks for nothing but its own state back.
const MAX_STATE_ROUND_TRIPS: usize = 3;

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && !name.trim().is_empty()
        && !name.chars().any(char::is_control)
}

/// Sends `notifications/cancelled` if dropped while still armed.
///
/// Used so abandoning an in-flight JSON-RPC request (Stop drops the
/// `tools/call` future) tells the server to stop. The guard is disarmed when
/// the request completes or times out, so those paths keep their own reason.
pub(crate) struct CancelNotifyOnDrop {
    pub transport: Arc<dyn Transport>,
    pub id: u64,
    pub reason: &'static str,
    pub armed: bool,
}

impl CancelNotifyOnDrop {
    pub fn disarm(&mut self) {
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
    /// Wait for the era probe, capped by `initialize_timeout`.
    pub probe_timeout: Duration,
    pub initialize_timeout: Duration,
    pub list_timeout: Duration,
    pub list_changed_debounce: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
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

/// Outcome of the `server/discover` probe.
enum Probe {
    Modern(Discovery),
    /// A modern server that refused the requested version and listed others.
    Rejected(Vec<String>),
    /// Not a modern answer. `conclusive` is `false` when nothing usable came
    /// back, for example because the server was still starting.
    Legacy {
        conclusive: bool,
    },
}

/// Why a connection attempt failed.
struct SetupFailure {
    error: McpError,
    /// The process exited before a handshake completed. Some legacy servers
    /// quit when the first message is not `initialize`.
    exited_after_probe: bool,
}

#[derive(Default)]
struct ClientState {
    tools: Vec<McpToolSpec>,
    closed: Option<String>,
    protocol_version: Option<String>,
    server_name: Option<String>,
    supports_tools: bool,
    /// A modern server that offers `tools/list_changed` to subscribers.
    can_subscribe: bool,
}

/// The tool-list subscription of a modern connection.
#[derive(Default)]
struct SubscriptionSlot {
    active: Option<ToolSubscription>,
    /// Set by `close` so a concurrent renegotiation cannot reopen it.
    closed: bool,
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
    next_id: Arc<AtomicU64>,
    options: ClientOptions,
    state: Mutex<ClientState>,
    progress_notifiers: Mutex<HashMap<u64, Arc<Notify>>>,
    session_generation: AtomicU64,
    subscription: Mutex<SubscriptionSlot>,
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
        Self::connect_with_hint(config, options, false).await
    }

    /// Like [`Self::connect`]. `known_legacy` skips the probe for a server
    /// that was legacy last time; a wrong hint only costs one failed request.
    pub(crate) async fn connect_with_hint(
        config: &McpServerConfig,
        options: ClientOptions,
        known_legacy: bool,
    ) -> McpResult<Arc<Self>> {
        let open = || -> McpResult<(Arc<dyn Transport>, TransportEventReceiver)> {
            let (events_tx, events_rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
            let transport: Arc<dyn Transport> = match &config.transport {
                McpTransport::Stdio { command, args, env } => {
                    StdioTransport::spawn(command, args, env, events_tx)?
                }
                McpTransport::Http { url, headers } => {
                    Arc::new(HttpTransport::new(url, headers, events_tx)?)
                }
            };
            Ok((transport, events_rx))
        };
        let (transport, events) = open()?;
        let id = config.id.clone();
        match Self::establish(id.clone(), transport, events, options, known_legacy).await {
            Err(failure) if failure.exited_after_probe => {
                tracing::debug!(
                    server = %id,
                    "mcp server exited after the version probe; restarting it with `initialize`"
                );
                let (transport, events) = open()?;
                Self::establish(id, transport, events, options, true).await
            }
            other => other,
        }
        .map_err(|failure| failure.error)
    }

    /// Completes the handshake over an already-constructed transport.
    pub async fn from_transport(
        server_id: String,
        transport: Arc<dyn Transport>,
        events: TransportEventReceiver,
        options: ClientOptions,
    ) -> McpResult<Arc<Self>> {
        Self::establish(server_id, transport, events, options, false)
            .await
            .map_err(|failure| failure.error)
    }

    async fn establish(
        server_id: String,
        transport: Arc<dyn Transport>,
        events: TransportEventReceiver,
        options: ClientOptions,
        known_legacy: bool,
    ) -> Result<Arc<Self>, SetupFailure> {
        let (changes, _) = watch::channel(0);
        let client = Arc::new(Self {
            server_id,
            transport,
            // The probe takes id 0, so a legacy session numbers its requests
            // from 1 whether or not it was probed.
            next_id: Arc::new(AtomicU64::new(u64::from(known_legacy))),
            options,
            state: Mutex::new(ClientState::default()),
            progress_notifiers: Mutex::new(HashMap::new()),
            session_generation: AtomicU64::new(0),
            subscription: Mutex::new(SubscriptionSlot::default()),
            reinit: tokio::sync::Mutex::new(()),
            changes,
        });
        let setup = async {
            client.handshake(known_legacy).await?;
            if lock(&client.state).supports_tools {
                client.refresh_tools().await?;
            }
            McpResult::Ok(())
        };
        if let Err(err) = setup.await {
            let exited_after_probe = !known_legacy
                && client.transport.binding() == TransportBinding::Stdio
                && matches!(err, McpError::Closed(_))
                && client.protocol_version().is_none();
            let mut message = err.to_string();
            let diagnostics = client.transport.diagnostics();
            if let Some(last) = diagnostics.last() {
                message = format!("{message} (server stderr: {last})");
            }
            client.transport.shutdown().await;
            let error = match err {
                McpError::UnsupportedVersion(_) | McpError::Unauthorized => err,
                McpError::Spawn { .. } | McpError::InvalidConfig(_) => err,
                _ => McpError::Protocol(message),
            };
            return Err(SetupFailure {
                error,
                exited_after_probe,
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

    /// The modern revision in use, or `None` for a legacy session.
    fn modern_version(&self) -> Option<String> {
        self.protocol_version().filter(|v| is_modern_version(v))
    }

    /// Whether the server was reached through the legacy `initialize` handshake.
    pub(crate) fn is_legacy(&self) -> bool {
        self.protocol_version()
            .is_some_and(|v| !is_modern_version(&v))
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

    /// Agrees on a protocol version with the server.
    ///
    /// `known_legacy` tries `initialize` first and probes only if the server
    /// refuses it.
    async fn handshake(&self, known_legacy: bool) -> McpResult<()> {
        let outcome = if known_legacy {
            match self.initialize(PROTOCOL_VERSION).await {
                Err(err) if refuses_initialize(&err) => {
                    tracing::debug!(
                        server = %self.server_id,
                        error = %err,
                        "mcp server refused `initialize`; probing its protocol era"
                    );
                    self.negotiate().await
                }
                other => other,
            }
        } else {
            self.negotiate().await
        };
        outcome.map_err(|err| match err {
            McpError::VersionRejected { supported } => no_common_version(&supported),
            other => other,
        })?;
        self.renew_subscription();
        Ok(())
    }

    /// Replaces the tool-list subscription to match the negotiated protocol.
    ///
    /// Called before tools are listed, so that a change made in between is
    /// reported rather than missed.
    fn renew_subscription(&self) {
        let version = self
            .modern_version()
            .filter(|_| lock(&self.state).can_subscribe);
        let mut slot = lock(&self.subscription);
        slot.active = None;
        if let Some(version) = version
            && !slot.closed
        {
            slot.active = Some(ToolSubscription::start(
                self.server_id.clone(),
                Arc::clone(&self.transport),
                Arc::clone(&self.next_id),
                version,
            ));
        }
    }

    /// Detects the server's era and completes the matching setup.
    async fn negotiate(&self) -> McpResult<()> {
        let timeout = self
            .options
            .probe_timeout
            .min(self.options.initialize_timeout);
        let conclusive = match self.probe(newest_modern_version(), timeout).await? {
            Probe::Legacy { conclusive } => conclusive,
            modern => return self.adopt(modern).await,
        };
        match self.initialize(PROTOCOL_VERSION).await {
            // The probe may have gone unanswered only because a modern server
            // was still starting. It is responding now, so ask again.
            Err(err) if !conclusive && refuses_initialize(&err) => {
                let probe = self
                    .probe(newest_modern_version(), self.options.initialize_timeout)
                    .await;
                match probe {
                    Ok(Probe::Legacy { .. }) | Err(_) => Err(err),
                    Ok(modern) => self.adopt(modern).await,
                }
            }
            other => other,
        }
    }

    /// Sends `server/discover` and classifies the answer.
    async fn probe(&self, version: &str, timeout: Duration) -> McpResult<Probe> {
        let params = with_request_meta(None, version);
        let answer = self
            .request_once("server/discover", Some(params), timeout, false, false)
            .await;
        match answer {
            Ok(result) => {
                Ok(Discovery::parse(&result)
                    .map_or(Probe::Legacy { conclusive: true }, Probe::Modern))
            }
            Err(McpError::VersionRejected { supported }) => Ok(Probe::Rejected(supported)),
            // A modern server refused for a reason `initialize` cannot fix.
            Err(err @ McpError::Rpc { code, .. }) if is_modern_error_code(code) => Err(err),
            // These say nothing about the era and would only repeat.
            Err(err @ (McpError::Unauthorized | McpError::Closed(_))) => Err(err),
            // The fallback must not depend on a particular error, because
            // legacy servers answer unknown requests in many different ways.
            Err(err) => {
                let conclusive = match &err {
                    McpError::Timeout(_) | McpError::Http(_) => false,
                    McpError::HttpStatus { status, .. } => *status < 500,
                    _ => true,
                };
                tracing::debug!(
                    server = %self.server_id,
                    error = %err,
                    conclusive,
                    "mcp server did not answer the version probe; falling back to `initialize`"
                );
                Ok(Probe::Legacy { conclusive })
            }
        }
    }

    /// Settles on the best version shared with a server that is not legacy-only.
    async fn adopt(&self, probe: Probe) -> McpResult<()> {
        let (offered, discovery) = match probe {
            Probe::Modern(discovery) => (discovery.supported.clone(), Some(discovery)),
            Probe::Rejected(supported) => (supported, None),
            Probe::Legacy { .. } => return self.initialize(PROTOCOL_VERSION).await,
        };
        if let Some(version) = newest_mutual(MODERN_PROTOCOL_VERSIONS, &offered) {
            let discovery = match discovery {
                Some(discovery) => discovery,
                None => match self.probe(version, self.options.initialize_timeout).await? {
                    Probe::Modern(discovery) => discovery,
                    _ => return Err(no_common_version(&offered)),
                },
            };
            self.transport.set_protocol_version(version);
            let mut state = lock(&self.state);
            state.protocol_version = Some(version.to_owned());
            state.server_name = discovery.server_name;
            state.supports_tools = discovery.supports_tools;
            state.can_subscribe = discovery.supports_tools && discovery.tools_list_changed;
            return Ok(());
        }
        // A dual-era server whose modern revisions are all unknown to Shale can
        // still be reached through a legacy revision it lists.
        match newest_mutual(SUPPORTED_PROTOCOL_VERSIONS, &offered) {
            Some(version) => self.initialize(version).await,
            None => Err(no_common_version(&offered)),
        }
    }

    /// Performs the legacy handshake, requesting `version`.
    async fn initialize(&self, version: &str) -> McpResult<()> {
        let params = json!({
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": protocol::client_info(),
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
            let offered = parse_versions(&json!([version])).unwrap_or_default();
            return Err(no_common_version(&offered));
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
        state.can_subscribe = false; // legacy servers notify without being asked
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

    /// Sends one request under the negotiated protocol era.
    async fn request_in_era(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        track_progress: bool,
    ) -> McpResult<Value> {
        let Some(version) = self.modern_version() else {
            return self
                .request_once(method, params, timeout, true, track_progress)
                .await;
        };
        // Over HTTP, dropping the request closes its response stream, which is
        // how a modern request is cancelled. Only stdio needs a notification.
        let cancellable = self.transport.binding() == TransportBinding::Stdio;
        let params = with_request_meta(params, &version);
        let result = self
            .request_once(method, Some(params), timeout, cancellable, track_progress)
            .await?;
        if result_type(&result)? == ResultType::InputRequired && method != "tools/call" {
            return Err(McpError::Protocol(format!(
                "server returned an `input_required` result for `{method}`"
            )));
        }
        Ok(result)
    }

    /// Sends a request, transparently renegotiating once if an HTTP session
    /// expired or the server no longer accepts the negotiated version. In both
    /// cases the server refused the request without acting on it.
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        track_progress: bool,
    ) -> McpResult<Value> {
        let generation = self.session_generation.load(Ordering::Acquire);
        match self
            .request_in_era(method, params.clone(), timeout, track_progress)
            .await
        {
            Err(McpError::SessionExpired | McpError::VersionRejected { .. }) => {
                self.reinitialize(generation).await?;
                match self
                    .request_in_era(method, params, timeout, track_progress)
                    .await
                {
                    Err(McpError::VersionRejected { supported }) => {
                        Err(no_common_version(&supported))
                    }
                    other => other,
                }
            }
            other => other,
        }
    }

    async fn reinitialize(&self, observed_generation: u64) -> McpResult<()> {
        let _guard = self.reinit.lock().await;
        if self.session_generation.load(Ordering::Acquire) != observed_generation {
            return Ok(()); // another task already re-established the session
        }
        tracing::debug!(server = %self.server_id, "mcp session is no longer valid; renegotiating");
        self.handshake(self.is_legacy()).await?;
        self.session_generation.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Lists every tool, following pagination, and replaces the cached list.
    pub async fn refresh_tools(&self) -> McpResult<Vec<McpToolSpec>> {
        let mut tools: Vec<McpToolSpec> = Vec::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut total_metadata_bytes: usize = 0;
        let mut header_bindings = ToolHeaderBindings::new();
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
                let entry_bytes = name
                    .len()
                    .saturating_add(description.len())
                    .saturating_add(schema_bytes);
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
                if self.transport.binding() == TransportBinding::StreamableHttp
                    && self.modern_version().is_some()
                {
                    match tool_header_bindings(&input_schema) {
                        Ok(bindings) if bindings.is_empty() => {}
                        Ok(bindings) => {
                            header_bindings.insert(name.to_owned(), bindings);
                        }
                        Err(reason) => {
                            tracing::warn!(
                                server = %self.server_id,
                                tool = %name,
                                reason = %reason,
                                "skipping mcp tool with an invalid header annotation"
                            );
                            continue;
                        }
                    }
                }
                seen_names.insert(name.to_owned());
                total_metadata_bytes = total_metadata_bytes.saturating_add(entry_bytes);
                tools.push(McpToolSpec {
                    server_id: self.server_id.clone(),
                    name: name.to_owned(),
                    description,
                    input_schema,
                });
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
        self.transport.set_tool_header_bindings(header_bindings);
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
    pub(crate) async fn call_tool_checked(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> (ToolCallOutput, CallHealth) {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let params = json!({"name": name, "arguments": arguments});
        match self.call_until_complete(params, timeout).await {
            Ok(output) => (output, CallHealth::Healthy),
            Err(McpError::Rpc { code, message })
                if code == HEADER_MISMATCH && self.modern_version().is_some() =>
            {
                // The headers came from a stale tool definition. Fetch the new
                // one but do not resend: the user approved this call against
                // the old definition.
                if let Err(err) = self.refresh_tools().await {
                    tracing::warn!(server = %self.server_id, error = %err, "tool refresh failed");
                }
                (
                    error_output(format!(
                        "{message} (the tool definition may have changed; the tool list was \
                         refreshed, so the call can be tried again)"
                    )),
                    CallHealth::Healthy,
                )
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

    /// Sends `tools/call`, resending it while a modern server asks only for its
    /// own state back.
    ///
    /// Such a result means the call has not completed, so the resend continues
    /// the call the user approved instead of starting another one. Requests for
    /// user input are refused because Shale declares no such capability.
    async fn call_until_complete(
        &self,
        mut params: Value,
        timeout: Duration,
    ) -> McpResult<ToolCallOutput> {
        for _ in 0..=MAX_STATE_ROUND_TRIPS {
            let result = self
                .request("tools/call", Some(params.clone()), timeout, true)
                .await?;
            if self.modern_version().is_none() || result_type(&result)? == ResultType::Complete {
                return Ok(format_tool_result(&result));
            }
            let wants_input = result
                .get("inputRequests")
                .and_then(Value::as_object)
                .is_some_and(|requests| !requests.is_empty());
            match result.get("requestState") {
                Some(state) if !wants_input => params["requestState"] = state.clone(),
                _ => {
                    return Ok(error_output(
                        "tool call failed: the tool needs more input from the user, which Shale \
                         does not support",
                    ));
                }
            }
        }
        Ok(error_output(
            "tool call failed: the server kept asking to repeat the call without completing it",
        ))
    }

    /// Shuts the transport down and marks the client closed.
    pub async fn close(&self) {
        let subscription = {
            let mut slot = lock(&self.subscription);
            slot.closed = true;
            slot.active.take()
        };
        if let Some(subscription) = subscription {
            subscription.stop().await;
        }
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

/// Whether a server that answered `initialize` this way might be modern-only.
/// Such servers reject it with an implementation-defined error.
fn refuses_initialize(err: &McpError) -> bool {
    match err {
        McpError::Rpc { .. } | McpError::VersionRejected { .. } => true,
        McpError::HttpStatus { status, .. } => (400..500).contains(status),
        _ => false,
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
                        "notifications/subscriptions/acknowledged" => {
                            let missed_changes = lock(&client.subscription)
                                .active
                                .as_ref()
                                .is_some_and(|s| s.acknowledged(params.as_ref()));
                            if missed_changes {
                                tools_dirty = true;
                                if refresh_fut.is_none() && debounce_sleep.is_none() {
                                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                                }
                            }
                        }
                        "notifications/cancelled" => {
                            if let Some(subscription) = &lock(&client.subscription).active {
                                subscription.cancelled_by_server(params.as_ref());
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
            .call_tool_checked("long_job", json!({}), Duration::from_millis(320))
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
            .call_tool_checked("long_job", json!({}), Duration::from_millis(120))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
        assert!(matches!(health, CallHealth::TransientFailure(_)));
        assert!(lock(&client.progress_notifiers).is_empty());

        client.close().await;
    }
}
