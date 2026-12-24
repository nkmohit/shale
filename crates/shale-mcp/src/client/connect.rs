//! Connects to a server and finds out which protocol era it speaks.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::mcp_credentials::{placeholder_arg_index, url_path_is_masked};
use shale_core::{McpServerConfig, McpTransport};
use tokio::sync::{Notify, watch};

use super::input::InputState;
use crate::elicitation::ElicitationBroker;
use crate::error::{FailureKind, McpError, McpResult};
use crate::http::HttpTransport;
use crate::oauth::OAuthSession;
use crate::protocol::{
    self, Discovery, FALLBACK_PROTOCOL_VERSION, MODERN_PROTOCOL_VERSIONS, PROTOCOL_VERSION,
    SUPPORTED_PROTOCOL_VERSIONS, is_modern_error_code, newest_modern_version, newest_mutual,
    no_common_version, parse_versions, refuses_version, with_request_meta,
};
use crate::stdio::StdioTransport;
use crate::subscription::{SubscribedLists, ToolSubscription};
use crate::transport::{
    TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportBinding, TransportEventReceiver,
    transport_event_channel,
};

use super::event_loop::{catalog_loop, event_loop};
use super::{CatalogRequests, ClientOptions, ClientState, McpClient, SubscriptionSlot, lock};

/// Refuses a configuration that still contains a masked credential, which means
/// its keychain entry is gone. The server would otherwise receive the
/// placeholder text and fail with a misleading authentication error.
fn reject_missing_credentials(transport: &McpTransport) -> McpResult<()> {
    let place = match transport {
        McpTransport::Stdio { args, .. } => args
            .iter()
            .position(|arg| placeholder_arg_index(arg).is_some())
            .map(|index| format!("argument {}", index + 1)),
        McpTransport::Http { url, .. } => {
            url_path_is_masked(url).then(|| "the server URL".to_owned())
        }
    };
    place.map_or(Ok(()), |place| {
        Err(McpError::InvalidConfig(format!(
            "the credential in {place} is missing from the keychain; edit the server and enter it again"
        )))
    })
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

impl McpClient {
    /// Connects to the server described by `config` and completes the handshake.
    ///
    /// Fails before anything is started or sent if a part of the configuration is missing.
    ///
    /// The client cannot ask the user anything, so it does not offer
    /// elicitation. See [`Self::connect_interactive`].
    pub async fn connect(config: &McpServerConfig, options: ClientOptions) -> McpResult<Arc<Self>> {
        Self::connect_with_hint(config, options, None, None, false).await
    }

    /// Like [`Self::connect`], but offers elicitation to the server and sends
    /// its requests for user input to `broker`, and takes bearer tokens for an
    /// HTTP server from `auth`.
    ///
    /// `known_legacy` skips the probe for a server that was legacy last time; a
    /// wrong hint only costs one failed request.
    pub(crate) async fn connect_interactive(
        config: &McpServerConfig,
        options: ClientOptions,
        auth: Option<Arc<OAuthSession>>,
        broker: ElicitationBroker,
        known_legacy: bool,
    ) -> McpResult<Arc<Self>> {
        Self::connect_with_hint(config, options, auth, Some(broker), known_legacy).await
    }

    async fn connect_with_hint(
        config: &McpServerConfig,
        options: ClientOptions,
        auth: Option<Arc<OAuthSession>>,
        broker: Option<ElicitationBroker>,
        known_legacy: bool,
    ) -> McpResult<Arc<Self>> {
        if let Some(reason) = config.transport.missing_parts_reason() {
            return Err(McpError::InvalidConfig(reason));
        }
        reject_missing_credentials(&config.transport)?;
        let open = async || -> McpResult<(Arc<dyn Transport>, TransportEventReceiver)> {
            let (events_tx, events_rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
            let transport: Arc<dyn Transport> = match &config.transport {
                McpTransport::Stdio { command, args, env } => {
                    StdioTransport::spawn(command, args, env, events_tx)?
                }
                McpTransport::Http { url, headers } => {
                    let (url, headers) = (url.clone(), headers.clone());
                    // Reads the OS proxy settings and certificate store, which block.
                    let built = tokio::task::spawn_blocking(move || {
                        HttpTransport::new(&url, &headers, events_tx)
                    })
                    .await
                    .map_err(|err| McpError::Http(format!("client setup failed: {err}")))?;
                    Arc::new(built?.with_auth(auth.clone()))
                }
            };
            Ok((transport, events_rx))
        };
        // A restarted server gets fresh bookkeeping: its predecessor's requests
        // are gone.
        let input = || InputState::new(config.name.clone(), broker.clone());
        let (transport, events) = open().await?;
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
                let (transport, events) = open().await?;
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
        let (catalog_requests, catalog_rx) = watch::channel(CatalogRequests::default());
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
            catalog_requests,
            catalog_generation: AtomicU64::new(0),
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
                McpError::UnsupportedVersion(_)
                | McpError::InsufficientScope(_)
                | McpError::Auth(_) => err.scrubbed(|text| client.transport.scrub(text)),
                McpError::Unauthorized => err,
                McpError::Spawn { .. } | McpError::InvalidConfig(_) => err,
                _ => McpError::Protocol(client.transport.scrub(&message)),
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
        // Prompts and resources load in the background: they are optional, so a
        // slow or failing list must not delay or break the connection.
        tokio::spawn(catalog_loop(
            Arc::downgrade(&client),
            catalog_rx,
            options.list_changed_debounce,
        ));
        client.request_catalog_refresh(true, true);
        Ok(client)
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

    /// Replaces the list subscription to match the negotiated protocol.
    ///
    /// Called before tools are listed, so that a change made in between is
    /// reported rather than missed.
    fn renew_subscription(&self) {
        let lists = lock(&self.state).subscribable;
        let version = self.modern_version().filter(|_| lists.any());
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
                lists,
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
            Err(
                err @ (McpError::Unauthorized
                | McpError::Auth(_)
                | McpError::InsufficientScope(_)
                | McpError::Closed(_)),
            ) => Err(err),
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
            // List changes now arrive through `subscriptions/listen`.
            self.transport.stop_server_stream();
            let mut state = lock(&self.state);
            state.protocol_version = Some(version.to_owned());
            state.server_name = discovery.server_name;
            state.supports_tools = discovery.supports_tools;
            state.supports_prompts = discovery.supports_prompts;
            state.supports_resources = discovery.supports_resources;
            state.supports_completions = discovery.supports_completions;
            state.subscribable = discovery.list_changed;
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
            return Err(no_common_version(&offered).scrubbed(|text| self.transport.scrub(text)));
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
        let supports = |capability: &str| {
            result
                .pointer(&format!("/capabilities/{capability}"))
                .is_some_and(Value::is_object)
        };
        state.supports_tools = supports("tools");
        state.supports_prompts = supports("prompts");
        state.supports_resources = supports("resources");
        state.supports_completions = supports("completions");
        // Legacy servers notify without being asked.
        state.subscribable = SubscribedLists::default();
        Ok(())
    }

    /// Whether `err` came from a server that has switched to the other protocol
    /// era since the handshake, for example because it was redeployed.
    ///
    /// Such a server refuses every request, but only some of its answers say
    /// why. After one that leaves it open, this asks with `server/discover`,
    /// which has no side effects.
    pub(super) async fn era_changed(&self, err: &McpError, generation: u64) -> bool {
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
    pub(super) async fn reinitialize(
        &self,
        observed_generation: u64,
        known_legacy: bool,
    ) -> McpResult<()> {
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
                // These say themselves what the user can do.
                err @ (McpError::Auth(_) | McpError::InsufficientScope(_)) => err,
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
