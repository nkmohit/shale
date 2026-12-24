//! MCP client: era detection, handshake, tool discovery and `tools/call` over
//! any transport.
//!
//! A new server is first sent `server/discover`, which only modern servers
//! understand. Any answer that is not recognizably modern, or no answer, means
//! a legacy server, and the client falls back to `initialize`. The result is
//! kept for the lifetime of the client and rechecked if it stops working.

mod input;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::{
    ConversationId, MAX_MCP_TOOL_TIMEOUT_SECS, McpServerConfig, McpToolSpec, McpTransport,
    ToolCallOutput, USER_CANCELLED_REASON,
};
use tokio::sync::{Notify, watch};

use self::input::{CallOutcome, InputState};
use crate::elicitation::ElicitationBroker;
use crate::error::{FailureKind, McpError, McpResult};
use crate::http::HttpTransport;
use crate::http_stream::BackgroundRetries;
use crate::jsonrpc::{MAX_JSON_DEPTH, exceeds_json_depth};
use crate::mirror::{ToolHeaderBindings, tool_header_bindings};
use crate::output::{error_output, format_tool_result, truncate_utf8};
use crate::protocol::{
    self, Discovery, FALLBACK_PROTOCOL_VERSION, HEADER_MISMATCH, MODERN_PROTOCOL_VERSIONS,
    PROTOCOL_VERSION, ResultType, SUPPORTED_PROTOCOL_VERSIONS, is_modern_error_code,
    is_modern_version, newest_modern_version, newest_mutual, no_common_version, parse_versions,
    refuses_version, result_type, with_request_meta,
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

fn is_valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && !name.trim().is_empty()
        && !name.chars().any(char::is_control)
}

/// Whether an `initialize` result declares `listChanged` for any capability.
fn advertises_list_changed(initialize_result: &Value) -> bool {
    initialize_result
        .get("capabilities")
        .and_then(Value::as_object)
        .is_some_and(|capabilities| {
            capabilities
                .values()
                .any(|capability| capability.get("listChanged") == Some(&Value::Bool(true)))
        })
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

/// The tool call a request belongs to, used to attribute server prompts.
#[derive(Debug, Clone)]
pub(crate) struct CallContext {
    pub(crate) tool_name: String,
    pub(crate) conversation_id: Option<ConversationId>,
}

/// Transport health classification returned alongside a tool call output.
#[derive(Debug, Clone)]
pub(crate) enum CallHealth {
    Healthy,
    /// The server could not be reached or could not start a session. It says
    /// nothing about how a running server behaves, so it never disconnects it.
    Unavailable,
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

impl CallHealth {
    /// Classifies a failed request.
    pub(crate) fn of_error(err: &McpError) -> Self {
        let reason = err.to_string();
        match err {
            McpError::Closed(_) | McpError::Unauthorized | McpError::UnsupportedVersion(_) => {
                Self::FatalFailure(reason)
            }
            // `Http` means that no connection could be made.
            McpError::Http(_)
            | McpError::HttpStatus {
                status: 502..=504, ..
            }
            | McpError::NotConnected(_)
            | McpError::SessionExpired
            | McpError::SessionUnavailable(_) => Self::Unavailable,
            _ => Self::TransientFailure(reason),
        }
    }
}

#[derive(Default)]
struct ClientState {
    tools: Vec<McpToolSpec>,
    closed: Option<String>,
    /// Why background attempts to reach the server ended. Only a new
    /// session or a successful request clears it, and only the user or a tool
    /// call can cause one.
    stopped: Option<String>,
    /// Background refreshes in a row that failed.
    background_retries: BackgroundRetries,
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
    input: InputState,
    /// Number of times the session was replaced.
    session_generation: AtomicU64,
    subscription: Mutex<SubscriptionSlot>,
    /// Session generation that the cached tool list came from.
    tools_generation: AtomicU64,
    /// Wakes the event loop after the session was replaced, or after the
    /// server answered again.
    session_replaced: Arc<Notify>,
    /// Asks the event loop to check the server after a call or the tool
    /// subscription did not reach it.
    unreachable_call: Arc<Notify>,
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
    ///
    /// The client cannot ask the user anything, so it does not offer
    /// elicitation. See [`Self::connect_interactive`].
    pub async fn connect(config: &McpServerConfig, options: ClientOptions) -> McpResult<Arc<Self>> {
        Self::connect_with_hint(config, options, None, false).await
    }

    /// Like [`Self::connect`], but offers elicitation to the server and sends
    /// its requests for user input to `broker`.
    ///
    /// `known_legacy` skips the probe for a server that was legacy last time; a
    /// wrong hint only costs one failed request.
    pub(crate) async fn connect_interactive(
        config: &McpServerConfig,
        options: ClientOptions,
        broker: ElicitationBroker,
        known_legacy: bool,
    ) -> McpResult<Arc<Self>> {
        Self::connect_with_hint(config, options, Some(broker), known_legacy).await
    }

    async fn connect_with_hint(
        config: &McpServerConfig,
        options: ClientOptions,
        broker: Option<ElicitationBroker>,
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
        // A restarted server gets fresh bookkeeping: its predecessor's requests
        // are gone.
        let input = || InputState::new(config.name.clone(), broker.clone());
        let (transport, events) = open()?;
        let id = config.id.clone();
        match Self::establish(
            id.clone(),
            transport,
            events,
            options,
            input(),
            known_legacy,
        )
        .await
        {
            Err(failure) if failure.exited_after_probe => {
                tracing::debug!(
                    server = %id,
                    "mcp server exited after the version probe; restarting it with `initialize`"
                );
                let (transport, events) = open()?;
                Self::establish(id, transport, events, options, input(), true).await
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
        let input = InputState::new(server_id.clone(), None);
        Self::establish(server_id, transport, events, options, input, false)
            .await
            .map_err(|failure| failure.error)
    }

    async fn establish(
        server_id: String,
        transport: Arc<dyn Transport>,
        events: TransportEventReceiver,
        options: ClientOptions,
        input: InputState,
        known_legacy: bool,
    ) -> Result<Arc<Self>, SetupFailure> {
        if input.can_ask() {
            events.answer_requests();
        }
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
            input,
            session_generation: AtomicU64::new(0),
            subscription: Mutex::new(SubscriptionSlot::default()),
            tools_generation: AtomicU64::new(0),
            session_replaced: Arc::new(Notify::new()),
            unreachable_call: Arc::new(Notify::new()),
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

    /// Why Shale stopped trying to reach the server, if it did. Unlike after
    /// [`Self::closed_reason`], a tool call still tries again.
    #[must_use]
    pub fn stopped_reason(&self) -> Option<String> {
        lock(&self.state).stopped.clone()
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
    /// refuses it for another reason than its version.
    async fn handshake(&self, known_legacy: bool) -> McpResult<()> {
        let outcome = if known_legacy {
            self.initialize_or_adopt(true).await
        } else {
            self.negotiate().await
        };
        outcome.map_err(|err| match err {
            McpError::VersionRejected { supported } => no_common_version(&supported),
            other => other.into_plain_rpc(),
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
                self.input.capabilities(),
                Arc::clone(&self.unreachable_call),
                self.input.log_policy(),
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
        // The probe may have gone unanswered only because a modern server was
        // still starting. If it refuses `initialize`, it is asked again.
        self.initialize_or_adopt(!conclusive).await
    }

    /// Performs the legacy handshake and reacts to a refusal.
    ///
    /// A server that does not accept [`PROTOCOL_VERSION`] should answer with a
    /// version it does support, but the specification also shows it refusing
    /// with an error that lists its versions. So a refusal because of the
    /// version is followed by one attempt with another version. After any other
    /// refusal, `probe_if_refused` asks whether the server is modern.
    async fn initialize_or_adopt(&self, probe_if_refused: bool) -> McpResult<()> {
        let refusal = match self.initialize(PROTOCOL_VERSION).await {
            Err(err) if refuses_initialize(&err) => err,
            other => return other,
        };
        let error = self.input.loggable(&refusal);
        tracing::debug!(server = %self.server_id, %error, "mcp server refused `initialize`");
        if let Some(mut supported) = refused_version(&refusal) {
            supported.retain(|version| version != PROTOCOL_VERSION);
            if !supported.is_empty() {
                return self.adopt(Probe::Rejected(supported)).await;
            }
            match self.initialize(FALLBACK_PROTOCOL_VERSION).await {
                Err(err) if refuses_initialize(&err) => {}
                other => return other,
            }
        }
        if probe_if_refused
            && let Ok(modern @ (Probe::Modern(_) | Probe::Rejected(_))) = self
                .probe(newest_modern_version(), self.options.initialize_timeout)
                .await
        {
            return self.adopt(modern).await;
        }
        Err(refusal)
    }

    /// Sends `server/discover` and classifies the answer.
    async fn probe(&self, version: &str, timeout: Duration) -> McpResult<Probe> {
        let params = with_request_meta(None, version, &self.input.capabilities());
        let answer = self
            .request_once("server/discover", Some(params), timeout, false, None)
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
                    McpError::Timeout(_) | McpError::Http(_) | McpError::ResponseLost(_) => false,
                    McpError::HttpStatus { status, .. } => {
                        *status < 500 && !matches!(status, 408 | 425 | 429)
                    }
                    _ => true,
                };
                tracing::debug!(
                    server = %self.server_id,
                    error = %self.input.loggable(&err),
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
                    _ => {
                        return Err(McpError::Protocol(format!(
                            "server lists protocol {version} but did not answer \
                             `server/discover` in it"
                        )));
                    }
                },
            };
            self.transport.set_protocol_version(version);
            // Tool changes now arrive through `subscriptions/listen`.
            self.transport.stop_server_stream();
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
            "capabilities": self.input.capabilities(),
            "clientInfo": protocol::client_info(),
        });
        let result = self
            .request_once(
                "initialize",
                Some(params),
                self.options.initialize_timeout,
                false,
                None,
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
        if advertises_list_changed(&result) {
            Arc::clone(&self.transport).open_server_stream();
        } else {
            self.transport.stop_server_stream();
        }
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
    /// user-cancel notification. A lost response sends reason
    /// `"response lost"`.
    ///
    /// When `call` is set, the request is a tool call: a `_meta.progressToken`
    /// matching the JSON-RPC request id is attached and each matching
    /// `notifications/progress` resets the inactivity deadline up to [`MAX_PROGRESS_EXTENDED_TIMEOUT`].
    /// The deadline does not run while the server waits for the user.
    async fn request_once(
        &self,
        method: &str,
        mut params: Option<Value>,
        timeout: Duration,
        cancellable: bool,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut cancel_on_drop = cancellable.then(|| CancelNotifyOnDrop {
            transport: Arc::clone(&self.transport),
            id,
            reason: USER_CANCELLED_REASON,
            armed: true,
        });

        let outcome = if let Some(call) = call {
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
            let active_call = self.input.begin_call(id, call);
            let mut waiting_for_user = active_call.waiting_for_user();
            let mut waiting_since: Option<tokio::time::Instant> = None;
            let mut hard_deadline =
                tokio::time::Instant::now() + MAX_PROGRESS_EXTENDED_TIMEOUT.max(timeout);
            let mut req_fut = self.transport.request(id, method, params);
            let mut deadline = Box::pin(tokio::time::sleep(timeout));
            let mut at_cap = deadline.deadline() >= hard_deadline;
            loop {
                tokio::select! {
                    result = &mut req_fut => break Ok(result),
                    () = &mut deadline, if waiting_since.is_none() => break Err(()),
                    Ok(()) = waiting_for_user.changed() => {
                        let now = tokio::time::Instant::now();
                        let waiting = *waiting_for_user.borrow_and_update() > 0;
                        match (waiting, waiting_since) {
                            (true, None) => waiting_since = Some(now),
                            (false, Some(since)) => {
                                // The user's time is not the server's: give the
                                // call a fresh window and move the cap along.
                                waiting_since = None;
                                hard_deadline += now - since;
                                let next = (now + timeout).min(hard_deadline);
                                at_cap = next >= hard_deadline;
                                deadline.as_mut().reset(next);
                            }
                            _ => {}
                        }
                    }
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
            Ok(Err(err @ McpError::ResponseLost(_))) => {
                // The server may still be working on the request. The guard
                // stays armed so that a Stop during this wait also cancels.
                if cancellable {
                    self.notify_cancelled(id, "response lost").await;
                }
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                Err(err)
            }
            Ok(result) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if method == "initialize" {
                    result
                } else {
                    result.map_err(McpError::into_plain_rpc)
                }
            }
            Err(()) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if cancellable {
                    self.notify_cancelled(id, "timeout").await;
                }
                Err(McpError::Timeout(timeout))
            }
        }
    }

    async fn notify_cancelled(&self, id: u64, reason: &str) {
        let params = json!({"requestId": id, "reason": reason});
        let _ = tokio::time::timeout(
            CANCEL_NOTIFY_TIMEOUT,
            self.transport
                .notify("notifications/cancelled", Some(params)),
        )
        .await;
    }

    /// Sends one request under the negotiated protocol era.
    async fn request_in_era(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        let Some(version) = self.modern_version() else {
            return self.request_once(method, params, timeout, true, call).await;
        };
        // Over HTTP, dropping the request closes its response stream, which is
        // how a modern request is cancelled. Only stdio needs a notification.
        let cancellable = self.transport.binding() == TransportBinding::Stdio;
        let params = with_request_meta(params, &version, &self.input.capabilities());
        let send = || self.request_once(method, Some(params.clone()), timeout, cancellable, call);
        let result = match send().await {
            // A modern stream cannot be resumed, so the specification wants the
            // request to be issued again with a new id. A tool call is not: the
            // user approved one call, and the lost one may have been carried out.
            Err(McpError::ResponseLost(reason)) if method != "tools/call" => {
                tracing::debug!(server = %self.server_id, method, %reason, "repeating mcp request");
                send().await?
            }
            other => other?,
        };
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
    ///
    /// It also renegotiates if the server refused the request because it now
    /// speaks the other era. A `tools/call` is then not repeated but fails with
    /// [`McpError::EraChanged`], because that refusal is only inferred.
    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        self.request_with_generation(method, params, timeout, call)
            .await
            .map(|(result, _)| result)
    }

    /// Like [`Self::request`], and also returns the session generation that
    /// answered. If the session was replaced meanwhile, it may be an older one.
    async fn request_with_generation(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<(Value, u64)> {
        let generation = self.session_generation.load(Ordering::Acquire);
        let sent = self
            .request_in_era(method, params.clone(), timeout, call)
            .await;
        match sent {
            Ok(result) => return Ok((result, generation)),
            Err(McpError::SessionExpired | McpError::VersionRejected { .. }) => {
                self.reinitialize(generation, self.is_legacy()).await?;
            }
            Err(err) if self.era_changed(&err, generation).await => {
                if let Err(failure) = self.reinitialize(generation, false).await {
                    let error = self.input.loggable(&failure);
                    tracing::debug!(server = %self.server_id, %error, "mcp renegotiation failed");
                    return Err(err);
                }
                if method == "tools/call" {
                    return Err(McpError::EraChanged(err.to_string()));
                }
            }
            Err(err) => return Err(err),
        }
        let generation = self.session_generation.load(Ordering::Acquire);
        match self.request_in_era(method, params, timeout, call).await {
            Err(McpError::VersionRejected { supported }) => Err(no_common_version(&supported)),
            other => other.map(|result| (result, generation)),
        }
    }

    /// Whether `err` came from a server that has switched to the other protocol
    /// era since the handshake, for example because it was redeployed.
    ///
    /// Such a server refuses every request, but only some of its answers say
    /// why. After one that leaves it open, this asks with `server/discover`,
    /// which has no side effects.
    async fn era_changed(&self, err: &McpError, generation: u64) -> bool {
        // A stdio server cannot be replaced without closing the connection.
        if self.transport.binding() != TransportBinding::StreamableHttp {
            return false;
        }
        let was_modern = self.modern_version().is_some();
        let suspicious = match err {
            McpError::HttpStatus { status: 400, .. } => true,
            McpError::Rpc { code, .. } => was_modern && !is_modern_error_code(*code),
            _ => false,
        };
        if !suspicious {
            return false;
        }
        let probe = self
            .probe(newest_modern_version(), self.options.probe_timeout)
            .await;
        let changed = match probe {
            Ok(Probe::Modern(found)) => {
                !was_modern && newest_mutual(MODERN_PROTOCOL_VERSIONS, &found.supported).is_some()
            }
            Ok(Probe::Legacy { conclusive }) => was_modern && conclusive,
            Ok(Probe::Rejected(_)) | Err(_) => false,
        };
        changed && self.session_generation.load(Ordering::Acquire) == generation
    }

    /// Starts a new session. `known_legacy` is passed to [`Self::handshake`].
    async fn reinitialize(&self, observed_generation: u64, known_legacy: bool) -> McpResult<()> {
        let _guard = self.reinit.lock().await;
        if self.session_generation.load(Ordering::Acquire) != observed_generation {
            return Ok(()); // another task already re-established the session
        }
        tracing::debug!(server = %self.server_id, "mcp session is no longer valid; renegotiating");
        self.handshake(known_legacy)
            .await
            .map_err(|err| match err {
                // `Rpc` would look like the server's answer to the caller's request.
                McpError::Rpc { code, message } => McpError::Protocol(format!(
                    "the server refused to start a new MCP session ({code}): {message}"
                )),
                err if FailureKind::of_error(&err) == FailureKind::Temporary => {
                    McpError::SessionUnavailable(err.to_string())
                }
                err => err,
            })?;
        self.session_generation.fetch_add(1, Ordering::AcqRel);
        // The server is back. Its failed refreshes still count, so a server that
        // only answers `initialize` is not refreshed without end.
        if lock(&self.state).stopped.take().is_some() {
            self.bump();
        }
        // The server may have been redeployed with other tools.
        self.session_replaced.notify_one();
        Ok(())
    }

    /// Records that the server answered a request in the current session.
    fn note_reachable(&self) {
        let (was_stopped, had_failures) = {
            let mut state = lock(&self.state);
            (
                state.stopped.take().is_some(),
                state.background_retries.reset(),
            )
        };
        Arc::clone(&self.transport).resume_server_stream();
        if let Some(subscription) = &mut lock(&self.subscription).active {
            subscription.resume();
        }
        if was_stopped || had_failures {
            // Repeats a refresh that failed meanwhile.
            self.session_replaced.notify_one();
        }
        if was_stopped {
            self.bump();
        }
    }

    /// Records a failed background refresh. Returns the pause before the next
    /// one, or `None` when Shale stops trying and shows the user why.
    fn note_background_failure(&self, err: &McpError) -> Option<Duration> {
        // The refresh finds out when the server is back, so the stream does not
        // have to ask as well.
        self.transport.pause_server_stream();
        if let Some(subscription) = &mut lock(&self.subscription).active {
            subscription.pause();
        }
        let pause = {
            let mut state = lock(&self.state);
            let pause = match FailureKind::of_error(err) {
                FailureKind::Temporary => state.background_retries.next_pause(None),
                FailureKind::Final => None,
            };
            if pause.is_none() {
                state.stopped = Some(err.stopped_message());
            }
            pause
        };
        if pause.is_none() {
            self.bump();
        }
        pause
    }

    /// Refreshes the tools in the background. Servers without tools are only
    /// asked whether they still answer.
    async fn refresh_in_background(&self) -> McpResult<()> {
        if lock(&self.state).supports_tools {
            return self.refresh_tools().await.map(drop);
        }
        // Modern revisions have no `ping`.
        let method = if self.modern_version().is_some() {
            "server/discover"
        } else {
            "ping"
        };
        self.request(method, None, self.options.list_timeout, None)
            .await?;
        // There is no list that could be out of date.
        self.tools_generation.store(
            self.session_generation.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.note_reachable();
        Ok(())
    }

    /// Whether the cached tool list predates the current session.
    fn tools_are_stale(&self) -> bool {
        self.tools_generation.load(Ordering::Acquire)
            != self.session_generation.load(Ordering::Acquire)
    }

    /// Lists every tool, following pagination, and replaces the cached list.
    pub async fn refresh_tools(&self) -> McpResult<Vec<McpToolSpec>> {
        let mut tools: Vec<McpToolSpec> = Vec::new();
        let mut seen_cursors: HashSet<String> = HashSet::new();
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut total_metadata_bytes: usize = 0;
        let mut header_bindings = ToolHeaderBindings::new();
        let mut cursor: Option<String> = None;
        // Oldest session any page came from. A list that spans two sessions
        // counts as stale and is fetched again.
        let mut listed_generation = u64::MAX;
        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let (result, generation) = self
                .request_with_generation(
                    "tools/list",
                    Some(params.unwrap_or_else(|| json!({}))),
                    self.options.list_timeout,
                    None,
                )
                .await?;
            listed_generation = listed_generation.min(generation);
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
        self.tools_generation
            .fetch_max(listed_generation, Ordering::AcqRel);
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
        if !self.tools_are_stale() {
            self.note_reachable();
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
        call: &CallContext,
        arguments: Value,
        timeout: Duration,
    ) -> (ToolCallOutput, CallHealth) {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let params = json!({"name": call.tool_name, "arguments": arguments});
        let result = match self.call_with_input(params, timeout, call).await {
            CallOutcome::Finished(result) => result,
            // The server is fine; the call just cannot go on.
            CallOutcome::Stopped(reason) => {
                if !self.input.is_disconnected() {
                    self.note_reachable();
                }
                return (error_output(reason), CallHealth::Healthy);
            }
        };
        match result {
            Ok(result) => {
                self.note_reachable();
                (format_tool_result(&result), CallHealth::Healthy)
            }
            Err(McpError::Rpc { code, message })
                if code == HEADER_MISMATCH && self.modern_version().is_some() =>
            {
                // The headers came from a stale tool definition. Fetch the new
                // one but do not resend: the user approved this call against
                // the old definition.
                self.note_reachable();
                if let Err(err) = self.refresh_tools().await {
                    let error = self.input.loggable(&err);
                    tracing::warn!(server = %self.server_id, error = %error, "tool refresh failed");
                }
                (
                    error_output(format!(
                        "{message} (the tool definition may have changed; the tool list was \
                         refreshed, so the call can be tried again)"
                    )),
                    CallHealth::Healthy,
                )
            }
            Err(
                McpError::Rpc { message, .. } | McpError::UrlElicitationRequired { message, .. },
            ) => {
                self.note_reachable();
                (error_output(message), CallHealth::Healthy)
            }
            Err(err @ McpError::EraChanged(_)) => {
                self.note_reachable();
                (
                    error_output(format!("tool call failed: {err}")),
                    CallHealth::Healthy,
                )
            }
            Err(McpError::Timeout(after)) => {
                let msg = format!("tool call failed: timed out after {}s", after.as_secs_f32());
                (error_output(&msg), CallHealth::TransientFailure(msg))
            }
            Err(err @ McpError::ResponseLost(_)) => (
                error_output(format!(
                    "tool call failed: {err}; the request may still have taken effect on the \
                     server, so check before calling the tool again"
                )),
                CallHealth::of_error(&err),
            ),
            Err(err) => {
                let health = CallHealth::of_error(&err);
                if matches!(health, CallHealth::Unavailable) && self.stopped_reason().is_none() {
                    self.unreachable_call.notify_one();
                }
                (error_output(format!("tool call failed: {err}")), health)
            }
        }
    }

    /// Shuts the transport down and marks the client closed.
    pub async fn close(&self) {
        // Before the shutdown, which can take a while.
        self.input.disconnect();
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
        self.input.disconnect();
        {
            let mut state = lock(&self.state);
            if state.closed.is_none() {
                state.closed = Some(reason.to_owned());
            }
        }
        self.bump();
    }
}

/// Whether a server that answered `initialize` this way might be modern-only
/// or want another version. Modern-only servers reject it with an
/// implementation-defined error.
fn refuses_initialize(err: &McpError) -> bool {
    match err {
        McpError::Rpc { .. }
        | McpError::VersionRejected { .. }
        | McpError::InitializeVersionRefused { .. } => true,
        // A proxy sends these while the server behind it restarts. Only a
        // JSON-RPC body shows that a `404` came from an MCP server.
        McpError::HttpStatus { status: 404, body } => body.contains("jsonrpc"),
        McpError::HttpStatus { status, .. } => {
            (400..500).contains(status) && FailureKind::of_status(*status) == FailureKind::Final
        }
        _ => false,
    }
}

/// The versions a server supports if it refused `initialize` because of the
/// requested one. The list is empty if the server did not send any.
fn refused_version(err: &McpError) -> Option<Vec<String>> {
    match err {
        McpError::VersionRejected { supported }
        | McpError::InitializeVersionRefused { supported, .. } => Some(supported.clone()),
        McpError::HttpStatus { body, .. } if refuses_version(body) => Some(Vec::new()),
        _ => None,
    }
}

type RefreshFuture = Pin<Box<dyn Future<Output = McpResult<()>> + Send>>;

async fn event_loop(
    weak_client: std::sync::Weak<McpClient>,
    mut events: TransportEventReceiver,
    debounce: Duration,
) {
    let mut tools_dirty = false;
    let mut debounce_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;
    let mut refresh_fut: Option<RefreshFuture> = None;
    let Some((session_replaced, unreachable_call)) = weak_client.upgrade().map(|client| {
        (
            Arc::clone(&client.session_replaced),
            Arc::clone(&client.unreachable_call),
        )
    }) else {
        return;
    };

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
                    TransportEvent::Request { id, params, origin, .. } => {
                        client.answer_elicitation(id, params.as_ref(), origin);
                    }
                    TransportEvent::Notification { method, params } => match method.as_str() {
                        "notifications/cancelled" => {
                            // Ends a question of the server, or its tool-list
                            // subscription. Ids that match neither are ignored.
                            client.input.cancel_server_request(params.as_ref());
                            if let Some(subscription) = &lock(&client.subscription).active {
                                subscription.cancelled_by_server(params.as_ref());
                            }
                        }
                        "notifications/elicitation/complete" => {
                            client.input.complete_url(params.as_ref());
                        }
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
                            // Without the text, which may repeat what the user
                            // entered in a form.
                            let level = params
                                .as_ref()
                                .and_then(|p| p.get("level"))
                                .and_then(Value::as_str)
                                .filter(|level| level.len() <= 16)
                                .unwrap_or("unknown");
                            tracing::debug!(server = %client.server_id, level, "mcp server log");
                        }
                        _ => {}
                    },
                }
            }

            () = session_replaced.notified() => {
                // A running refresh is checked for staleness when it ends. A
                // pause after a failure is cut short: the server is back.
                if refresh_fut.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }

            () = unreachable_call.notified() => {
                // Does not cut a pause short, so that calls during an outage do
                // not use up the background attempts.
                tools_dirty = true;
                if refresh_fut.is_none() && debounce_sleep.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }

            () = async {
                if let Some(sleep) = debounce_sleep.as_mut() {
                    sleep.as_mut().await;
                }
            }, if debounce_sleep.is_some() && refresh_fut.is_none() => {
                debounce_sleep = None;
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                if client.stopped_reason().is_some() {
                    // Kept for when a call or the user reaches the server.
                    tools_dirty = true;
                    continue;
                }
                if !std::mem::take(&mut tools_dirty) && !client.tools_are_stale() {
                    continue;
                }
                refresh_fut = Some(Box::pin(async move { client.refresh_in_background().await }));
            }

            res = async {
                if let Some(fut) = refresh_fut.as_mut() {
                    fut.as_mut().await
                } else {
                    std::future::pending().await
                }
            }, if refresh_fut.is_some() => {
                refresh_fut = None;
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                let failure = match res {
                    Ok(()) if client.tools_are_stale() => Some(McpError::SessionExpired),
                    Ok(()) => None,
                    Err(err) => {
                        let error = client.input.loggable(&err);
                        tracing::warn!(server = %client.server_id, error = %error, "tool refresh failed");
                        Some(err)
                    }
                };
                match failure {
                    // The server works, it only refused this request.
                    Some(McpError::Rpc { .. } | McpError::UrlElicitationRequired { .. }) => {
                        client.note_reachable();
                    }
                    Some(err) => {
                        tools_dirty = true;
                        debounce_sleep = client
                            .note_background_failure(&err)
                            .map(|pause| Box::pin(tokio::time::sleep(pause)));
                        continue;
                    }
                    None => {}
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

    fn long_job() -> CallContext {
        CallContext {
            tool_name: "long_job".to_owned(),
            conversation_id: None,
        }
    }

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
            .call_tool_checked(&long_job(), json!({}), Duration::from_millis(320))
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
            .call_tool_checked(&long_job(), json!({}), Duration::from_millis(120))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
        assert!(matches!(health, CallHealth::TransientFailure(_)));
        assert!(lock(&client.progress_notifiers).is_empty());

        client.close().await;
    }

    /// Works until `failure` is set, which then answers every request.
    #[derive(Default)]
    struct FailingMockTransport {
        failure: Mutex<Option<fn() -> McpError>>,
        lists: AtomicU64,
        calls: AtomicU64,
        stream_paused: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Transport for FailingMockTransport {
        async fn request(
            &self,
            _id: u64,
            method: &str,
            _params: Option<Value>,
        ) -> McpResult<Value> {
            match method {
                "tools/list" => self.lists.fetch_add(1, Ordering::SeqCst),
                "tools/call" => self.calls.fetch_add(1, Ordering::SeqCst),
                _ => 0,
            };
            if let Some(failure) = *lock(&self.failure) {
                return Err(failure());
            }
            Ok(match method {
                "initialize" => json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                }),
                "tools/list" => json!({"tools": [{"name": "job"}]}),
                _ => json!({"content": [{"type": "text", "text": "done"}]}),
            })
        }

        async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
            Ok(())
        }

        fn pause_server_stream(&self) {
            self.stream_paused.store(true, Ordering::SeqCst);
        }

        fn resume_server_stream(self: Arc<Self>) {
            self.stream_paused.store(false, Ordering::SeqCst);
        }

        async fn shutdown(&self) {}
    }

    async fn failing_client() -> (
        Arc<FailingMockTransport>,
        TransportEventSender,
        Arc<McpClient>,
    ) {
        let (events, receiver) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport = Arc::new(FailingMockTransport::default());
        let client = McpClient::from_transport(
            "srv".to_owned(),
            Arc::clone(&transport) as Arc<dyn Transport>,
            receiver,
            ClientOptions::default(),
        )
        .await
        .expect("connect");
        (transport, events, client)
    }

    async fn call_job(client: &McpClient) -> ToolCallOutput {
        let call = CallContext {
            tool_name: "job".to_owned(),
            conversation_id: None,
        };
        client
            .call_tool_checked(&call, json!({}), Duration::from_secs(5))
            .await
            .0
    }

    const LONG_AFTER: Duration = Duration::from_secs(3_600);

    #[tokio::test(start_paused = true)]
    async fn temporary_failures_end_after_a_limit_and_a_call_recovers() {
        let failures: [fn() -> McpError; 3] = [
            || McpError::Http("connection refused".into()),
            || McpError::SessionUnavailable("server returned HTTP 404: ".into()),
            || McpError::SessionExpired,
        ];
        for failure in failures {
            let (transport, events, client) = failing_client().await;
            *lock(&transport.failure) = Some(failure);
            events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(client.stopped_reason(), None, "a short outage is hidden");

            tokio::time::sleep(LONG_AFTER).await;
            let lists = transport.lists.load(Ordering::SeqCst);
            let reason = client.stopped_reason().expect("gave up");
            assert!(reason.contains("next tool call tries again"), "{reason}");
            assert!(transport.stream_paused.load(Ordering::SeqCst));
            let first_connect = 1;
            let attempts = u64::from(crate::http_stream::MAX_BACKGROUND_ATTEMPTS);
            if matches!(failure(), McpError::SessionExpired) {
                assert!(lists <= first_connect + 2 * attempts, "{lists}");
            } else {
                assert_eq!(lists, first_connect + attempts);
            }

            // Neither time, a notification nor a failed call starts them again.
            events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
            assert!(call_job(&client).await.is_error);
            tokio::time::sleep(LONG_AFTER).await;
            assert_eq!(transport.lists.load(Ordering::SeqCst), lists);
            assert!(client.stopped_reason().is_some());

            *lock(&transport.failure) = None;
            assert!(!call_job(&client).await.is_error);
            assert_eq!(client.stopped_reason(), None);
            assert!(!transport.stream_paused.load(Ordering::SeqCst));
            tokio::time::sleep(LONG_AFTER).await;
            assert_eq!(transport.lists.load(Ordering::SeqCst), lists + 1);
            client.close().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn final_failures_are_never_repeated() {
        type FailureAndAdvice = (fn() -> McpError, &'static str);
        let failures: [FailureAndAdvice; 4] = [
            (|| McpError::Unauthorized, "credentials"),
            (
                || McpError::HttpStatus {
                    status: 403,
                    body: String::new(),
                },
                "credentials",
            ),
            (
                || McpError::HttpStatus {
                    status: 410,
                    body: String::new(),
                },
                "address",
            ),
            (|| McpError::UnsupportedVersion("1".into()), "Update"),
        ];
        for (failure, advice) in failures {
            let (transport, events, client) = failing_client().await;
            *lock(&transport.failure) = Some(failure);
            events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
            tokio::time::sleep(LONG_AFTER).await;
            assert_eq!(transport.lists.load(Ordering::SeqCst), 2);
            let reason = client.stopped_reason().expect("stopped");
            assert!(reason.contains(advice), "{reason}");
            client.close().await;
        }
    }

    /// A modern server without tools. Records the methods it receives.
    #[derive(Default)]
    struct ModernMockTransport {
        methods: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Transport for ModernMockTransport {
        async fn request(&self, _id: u64, method: &str, _: Option<Value>) -> McpResult<Value> {
            lock(&self.methods).push(method.to_owned());
            match method {
                "server/discover" => Ok(json!({
                    "supportedVersions": MODERN_PROTOCOL_VERSIONS,
                    "capabilities": {},
                })),
                _ => Err(McpError::Rpc {
                    code: -32601,
                    message: "Method not found".into(),
                }),
            }
        }

        async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
            Ok(())
        }

        async fn shutdown(&self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn modern_server_without_tools_is_never_pinged() {
        let (events, receiver) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
        let transport = Arc::new(ModernMockTransport::default());
        let client = McpClient::from_transport(
            "srv".to_owned(),
            Arc::clone(&transport) as Arc<dyn Transport>,
            receiver,
            ClientOptions::default(),
        )
        .await
        .expect("connect");
        events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            *lock(&transport.methods),
            ["server/discover", "server/discover"]
        );
        client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn refused_tool_list_keeps_a_working_server_connected() {
        let (transport, events, client) = failing_client().await;
        *lock(&transport.failure) = Some(|| McpError::Rpc {
            code: -32603,
            message: "busy".into(),
        });
        events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
        tokio::time::sleep(LONG_AFTER).await;
        assert_eq!(transport.lists.load(Ordering::SeqCst), 2);
        assert_eq!(client.stopped_reason(), None);
        client.close().await;
    }

    #[tokio::test(start_paused = true)]
    async fn call_that_does_not_reach_the_server_leads_to_a_visible_stop() {
        let (transport, _events, client) = failing_client().await;
        *lock(&transport.failure) =
            Some(|| McpError::SessionUnavailable("server returned HTTP 404: ".into()));
        assert!(call_job(&client).await.is_error);
        tokio::time::sleep(LONG_AFTER).await;
        assert!(client.stopped_reason().is_some());
        // The call itself was sent once.
        assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
        client.close().await;
    }
}
