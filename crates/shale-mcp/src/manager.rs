//! Multi-server MCP manager with an explicit tool-call approval gate.
//!
//! `tools/call` is only ever dispatched from [`McpManager::await_and_execute_if`],
//! after the exact [`ToolCallId`] has gone through `Pending → Approved` in the
//! [`ApprovalGate`].

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::Value;
use shale_core::mcp::{
    DEFAULT_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS, MIN_MCP_TOOL_TIMEOUT_SECS,
    REDACTED_PLACEHOLDER, redact_url,
};
use shale_core::mcp_credentials::{arg_credentials, url_path_credentials};
use shale_core::{
    ConversationId, McpCatalog, McpCompletionRef, McpOAuthIndexStore, McpServerAuth,
    McpServerConfig, McpServerStatus, McpToolSpec, McpTransport, SecretStore, TextOrigin,
    ToolCallId, ToolCallOutput, ToolCallRecord,
};
use tokio::sync::watch;

use crate::approval::{ApprovalError, ApprovalGate, Decision, ToolAllowKey};
use crate::client::{CallContext, CallHealth, ClientOptions, McpClient};
use crate::context::{McpParts, McpPromptMessage, McpResourceContent, single_line_label};
use crate::elicitation::ElicitationBroker;
use crate::error::{McpError, McpResult};
use crate::oauth::{self, BrowserLauncher, OAuthOptions, OAuthSession};
use crate::output::error_output;
use crate::redact::SecretScrubber;

/// Longest per-call timeout honoured by [`McpManager::await_and_execute`].
pub const MAX_CALL_TIMEOUT: Duration = Duration::from_secs(MAX_MCP_TOOL_TIMEOUT_SECS);
/// Default per-call timeout.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(DEFAULT_MCP_TOOL_TIMEOUT_SECS);
/// Consecutive transport/protocol failures allowed before automatically
/// disconnecting an unhealthy MCP server. Failures to reach the server do not
/// count, so that it can be used again after an outage.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Scrubs configured secret env values, argument credentials, HTTP header
/// values, and URL path / query / fragment / userinfo credentials from server
/// error strings before they reach UI state or events.
fn scrub_server_secrets(config: &McpServerConfig, text: &str) -> String {
    let mut out = text.to_owned();
    let scrub_token = |buf: &mut String, secret: &str| {
        let trimmed = secret.trim();
        if trimmed.len() >= 4 {
            *buf = buf.replace(trimmed, REDACTED_PLACEHOLDER);
        }
    };
    let scrub_kv_segment = |buf: &mut String, segment: &str| {
        scrub_token(buf, segment);
        for pair in segment.split('&') {
            if let Some((_, val)) = pair.split_once('=') {
                scrub_token(buf, val);
            }
            scrub_token(buf, pair);
        }
    };
    match &config.transport {
        McpTransport::Stdio { args, env, .. } => {
            out = SecretScrubber::new(arg_credentials(args)).scrub(&out);
            for value in env.values() {
                scrub_token(&mut out, value);
            }
        }
        McpTransport::Http { url, headers } => {
            let trimmed_url = url.trim();
            if !trimmed_url.is_empty() {
                let safe_url = redact_url(trimmed_url);
                if safe_url != trimmed_url {
                    out = out.replace(trimmed_url, &safe_url);
                }
                let before_frag = if let Some((before, frag)) = trimmed_url.split_once('#') {
                    scrub_kv_segment(&mut out, frag);
                    before
                } else {
                    trimmed_url
                };
                let before_query = if let Some((before, query)) = before_frag.split_once('?') {
                    scrub_kv_segment(&mut out, query);
                    before
                } else {
                    before_frag
                };
                let after_scheme = before_query
                    .find("://")
                    .filter(|&pos| !before_query[..pos].contains('/'))
                    .map(|pos| &before_query[pos + 3..])
                    .or_else(|| before_query.strip_prefix("//"))
                    .unwrap_or(before_query);
                let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
                if let Some(at_pos) = authority.rfind('@') {
                    let userinfo = &authority[..at_pos];
                    scrub_token(&mut out, userinfo);
                    if let Some((user, pass)) = userinfo.split_once(':') {
                        scrub_token(&mut out, user);
                        scrub_token(&mut out, pass);
                    }
                }
            }
            out = SecretScrubber::new(url_path_credentials(url)).scrub(&out);
            for value in headers.values() {
                let raw = value.trim();
                scrub_token(&mut out, raw);
                for prefix in ["Bearer ", "bearer ", "Basic ", "basic "] {
                    if let Some(token) = raw.strip_prefix(prefix) {
                        scrub_token(&mut out, token);
                    }
                }
            }
        }
    }
    out
}

/// Maximum byte length of a list failure shown in a server's status.
const MAX_FAILURE_TEXT_BYTES: usize = 300;

/// Whether a failed request means the connection itself is unhealthy.
fn health_for_error(err: &McpError) -> CallHealth {
    match err {
        // The server answered; it just rejected the request.
        McpError::Rpc { .. } | McpError::UrlElicitationRequired { .. } => CallHealth::Healthy,
        _ => CallHealth::of_error(err),
    }
}

struct ServerEntry {
    config: McpServerConfig,
    /// Present for HTTP servers without a configured `Authorization` header.
    auth: Option<Arc<OAuthSession>>,
    client: Option<Arc<McpClient>>,
    connecting: bool,
    last_error: Option<String>,
    consecutive_failures: u32,
    /// The last connection used the legacy protocol, so the next one can skip
    /// the era probe. Cleared when the configuration changes.
    known_legacy: bool,
}

impl ServerEntry {
    fn live_client(&self) -> Option<&Arc<McpClient>> {
        self.client.as_ref().filter(|c| c.closed_reason().is_none())
    }

    fn status(&self) -> McpServerStatus {
        if self.connecting {
            return McpServerStatus::Connecting;
        }
        if let Some(client) = &self.client {
            return match client.closed_reason().or_else(|| client.stopped_reason()) {
                Some(reason) => McpServerStatus::Error(scrub_server_secrets(&self.config, &reason)),
                None => McpServerStatus::Connected {
                    tool_count: client.tools().len(),
                },
            };
        }
        match &self.last_error {
            Some(err) => McpServerStatus::Error(scrub_server_secrets(&self.config, err)),
            None => McpServerStatus::Disconnected,
        }
    }
}

/// Finds a tool that can be called now, with the server entry and live client
/// that offer it.
fn callable_tool_in<'a>(
    servers: &'a [ServerEntry],
    server_id: &str,
    tool_name: &str,
) -> Result<(&'a ServerEntry, &'a Arc<McpClient>, McpToolSpec), ApprovalError> {
    let entry = servers
        .iter()
        .find(|s| s.config.id == server_id)
        .ok_or_else(|| ApprovalError::UnknownServer(server_id.to_owned()))?;
    if !entry.config.enabled {
        return Err(ApprovalError::ServerDisabled(server_id.to_owned()));
    }
    let client = entry
        .live_client()
        .ok_or_else(|| ApprovalError::ServerNotConnected(server_id.to_owned()))?;
    let spec = client
        .tools()
        .into_iter()
        .find(|t| t.name == tool_name)
        .ok_or_else(|| ApprovalError::UnknownTool {
            server: server_id.to_owned(),
            tool: tool_name.to_owned(),
        })?;
    Ok((entry, client, spec))
}

struct Inner {
    servers: Mutex<Vec<ServerEntry>>,
    gate: ApprovalGate,
    elicitations: ElicitationBroker,
    changes: watch::Sender<u64>,
    options: ClientOptions,
    /// Tools the host application runs itself. They share the approval gate
    /// with MCP tools but have no server connection.
    builtin_tools: Vec<McpToolSpec>,
    oauth: Option<OAuthContext>,
}

/// What every server needs to offer OAuth sign-in.
struct OAuthContext {
    secrets: Arc<dyn SecretStore>,
    index: Arc<dyn McpOAuthIndexStore>,
    options: OAuthOptions,
}

impl Inner {
    fn servers(&self) -> MutexGuard<'_, Vec<ServerEntry>> {
        self.servers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bump(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    fn is_builtin_server(&self, server_id: &str) -> bool {
        self.builtin_tools.iter().any(|t| t.server_id == server_id)
    }
}

/// Owns every configured MCP server and the approval gate.
#[derive(Clone)]
pub struct McpManager {
    inner: Arc<Inner>,
}

impl fmt::Debug for McpManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let summary: Vec<(String, McpServerStatus, u32)> = self
            .inner
            .servers()
            .iter()
            .map(|s| (s.config.id.clone(), s.status(), s.consecutive_failures))
            .collect();
        f.debug_struct("McpManager")
            .field("servers", &summary)
            .field("gate", &self.inner.gate)
            .finish()
    }
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new()
    }
}

struct DiscardOnDrop<'a> {
    gate: &'a ApprovalGate,
    id: ToolCallId,
    armed: bool,
    /// Set once `tools/call` is dispatched and left set until the guard is
    /// disarmed. A drop in that window, including while server health is
    /// recorded, must not look like a user denial.
    started: bool,
}

impl Drop for DiscardOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.started {
            self.gate.note_cancelled_after_start(self.id);
        } else {
            self.gate.discard(self.id);
        }
    }
}

/// Outcome of waiting for the user's decision on one tool call.
enum DecidedCall<'a> {
    /// Finalized as denied; nothing may run.
    Denied(Box<ToolCallRecord>),
    /// Cleared to run once. Dropping `guard` cleans up an unfinished call.
    Authorized {
        guard: DiscardOnDrop<'a>,
        record: Box<ToolCallRecord>,
        /// Schema the `Always allow` grant was bound to, if it was auto-approved.
        auto_approved_schema: Option<Value>,
    },
}

impl McpManager {
    #[must_use]
    pub fn new() -> Self {
        Self::with_options(ClientOptions::default())
    }

    #[must_use]
    pub fn with_options(options: ClientOptions) -> Self {
        Self::build(options, Vec::new(), None)
    }

    /// Creates a manager whose approval gate also covers `builtin_tools`, which
    /// the caller executes through [`Self::await_and_execute_builtin`].
    ///
    /// Their server ids are reserved: an MCP server configured with one of them
    /// cannot connect, so it can never inherit a built-in tool's approvals.
    #[must_use]
    pub fn with_builtin_tools(builtin_tools: Vec<McpToolSpec>) -> Self {
        Self::build(ClientOptions::default(), builtin_tools, None)
    }

    /// Like [`Self::with_builtin_tools`], and remote servers can sign in with
    /// OAuth. Tokens are kept only in `secrets`, and `index` records which
    /// entries exist there.
    #[must_use]
    pub fn with_oauth(
        builtin_tools: Vec<McpToolSpec>,
        secrets: Arc<dyn SecretStore>,
        index: Arc<dyn McpOAuthIndexStore>,
        options: OAuthOptions,
    ) -> Self {
        Self::build(
            ClientOptions::default(),
            builtin_tools,
            Some(OAuthContext {
                secrets,
                index,
                options,
            }),
        )
    }

    fn build(
        options: ClientOptions,
        builtin_tools: Vec<McpToolSpec>,
        oauth: Option<OAuthContext>,
    ) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                servers: Mutex::new(Vec::new()),
                gate: ApprovalGate::new(),
                elicitations: ElicitationBroker::default(),
                changes,
                options,
                builtin_tools,
                oauth,
            }),
        }
    }

    /// Receiver bumped whenever statuses, tool lists, or approval policy may
    /// have changed.
    #[must_use]
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// The underlying gate (read-only inspection such as `pending()`).
    #[must_use]
    pub fn gate(&self) -> &ApprovalGate {
        &self.inner.gate
    }

    /// Server requests for user input that wait for an answer.
    #[must_use]
    pub fn elicitations(&self) -> &ElicitationBroker {
        &self.inner.elicitations
    }

    // ---- server lifecycle -------------------------------------------------

    /// Adds or replaces a server definition. A replaced server is disconnected
    /// and any prior `Always allow` grants scoped to `config.id` are revoked.
    pub async fn upsert_server(&self, config: McpServerConfig) {
        let server_id = config.id.clone();
        let existed = self
            .inner
            .servers()
            .iter()
            .any(|s| s.config.id == server_id);
        if existed {
            self.disconnect(&server_id).await;
        }
        // Reconfiguring (or re-adding) a server always revokes prior Always allow
        // grants for that server_id so credentials, transport, or endpoint changes
        // cannot inherit old approvals.
        self.inner.gate.revoke_always_allow_for_server(&server_id);
        let auth = self.replace_auth_session(&config, existed).await;
        {
            let mut servers = self.inner.servers();
            if let Some(entry) = servers.iter_mut().find(|s| s.config.id == server_id) {
                entry.config = config;
                entry.auth = auth;
                entry.last_error = None;
                entry.consecutive_failures = 0;
                entry.known_legacy = false;
            } else {
                servers.push(ServerEntry {
                    config,
                    auth,
                    client: None,
                    connecting: false,
                    last_error: None,
                    consecutive_failures: 0,
                    known_legacy: false,
                });
            }
        }
        self.inner.bump();
    }

    /// Session for the new definition of a server. The old one is kept if it is
    /// for the same URL, because two sessions would use up each other's refresh
    /// token. Otherwise it has finished writing when this returns.
    async fn replace_auth_session(
        &self,
        config: &McpServerConfig,
        existed: bool,
    ) -> Option<Arc<OAuthSession>> {
        let auth = self.oauth_session(config);
        if let Ok(previous) = self.auth_session(&config.id) {
            if auth
                .as_ref()
                .is_some_and(|auth| auth.has_same_server(&previous))
            {
                previous.restart().await;
                return Some(previous);
            }
            previous.close().await;
        }
        if existed
            && auth.is_none()
            && let Some(context) = &self.inner.oauth
        {
            // The server no longer signs in with OAuth, so nothing would ever
            // read its old tokens again. If this fails, the index still names
            // them, and deleting the server tries once more.
            let (secrets, index) = (Arc::clone(&context.secrets), Arc::clone(&context.index));
            if let Err(err) = oauth::forget_server(secrets, index, &config.id).await {
                tracing::warn!(server_id = %config.id, error = %err, "could not delete MCP OAuth credentials");
            }
        }
        auth
    }

    /// Builds the OAuth session for a server that can use one: HTTP without an
    /// `Authorization` header of its own.
    fn oauth_session(&self, config: &McpServerConfig) -> Option<Arc<OAuthSession>> {
        let context = self.inner.oauth.as_ref()?;
        let McpTransport::Http { url, headers } = &config.transport else {
            return None;
        };
        if headers
            .keys()
            .any(|name| name.trim().eq_ignore_ascii_case("authorization"))
        {
            return None;
        }
        let inner = Arc::downgrade(&self.inner);
        // An invalid URL is reported by `connect`, which validates it as well.
        OAuthSession::new(
            &config.id,
            url,
            Arc::clone(&context.secrets),
            Arc::clone(&context.index),
            context.options.clone(),
            Box::new(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.bump();
                }
            }),
        )
        .ok()
    }

    /// Signs a server out and deletes all its OAuth credentials, also those that
    /// the OS keychain cannot show yet. Waits for a refresh in progress, which
    /// would otherwise store new tokens afterwards.
    ///
    /// # Errors
    /// Fails if a credential could not be deleted. It can then be tried again.
    pub async fn forget_sign_in(&self, server_id: &str) -> McpResult<()> {
        if let Ok(session) = self.auth_session(server_id) {
            return session.forget().await;
        }
        let Some(context) = &self.inner.oauth else {
            return Ok(());
        };
        let (secrets, index) = (Arc::clone(&context.secrets), Arc::clone(&context.index));
        oauth::forget_server(secrets, index, server_id).await
    }

    /// Looks for a stored sign-in again after the OS keychain became readable.
    /// Returns whether one was found, so that connecting again can help.
    pub async fn reload_sign_in(&self, server_id: &str) -> bool {
        match self.auth_session(server_id) {
            Ok(session) => session.reload().await,
            Err(_) => false,
        }
    }

    fn auth_session(&self, server_id: &str) -> McpResult<Arc<OAuthSession>> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(|s| s.auth.clone())
            .ok_or_else(|| {
                McpError::InvalidConfig(format!("server `{server_id}` does not support sign-in"))
            })
    }

    /// Signs in to a remote server through the browser that `launcher` opens,
    /// and stores the tokens. Does not connect (call [`Self::connect`]).
    /// Returns `false` if the user cancelled or started over.
    ///
    /// # Errors
    /// Returns [`McpError::Auth`] when discovery, registration, or validation of
    /// the authorization response fails.
    pub async fn sign_in(&self, server_id: &str, launcher: BrowserLauncher) -> McpResult<bool> {
        self.auth_session(server_id)?.sign_in(launcher).await
    }

    /// Cancels a sign-in in progress; otherwise deletes the server's tokens and
    /// disconnects it. Returns `true` if the server was signed out.
    pub async fn sign_out(&self, server_id: &str) -> McpResult<bool> {
        let session = self.auth_session(server_id)?;
        if session.cancel_sign_in() {
            return Ok(false);
        }
        self.disconnect(server_id).await;
        session.sign_out().await?;
        Ok(true)
    }

    /// Sets or clears the OAuth client ID the user registered for a server.
    pub async fn set_oauth_client_id(
        &self,
        server_id: &str,
        client_id: Option<String>,
    ) -> McpResult<()> {
        self.auth_session(server_id)?.set_client_id(client_id).await
    }

    /// Sign-in state of every server that can use OAuth.
    #[must_use]
    pub fn auth_states(&self) -> Vec<McpServerAuth> {
        self.inner
            .servers()
            .iter()
            .filter_map(|s| s.auth.as_ref().map(|auth| auth.auth()))
            .collect()
    }

    /// Disconnects and forgets a server, revoking its `Always allow` grants and
    /// deleting its OAuth credentials.
    pub async fn remove_server(&self, server_id: &str) {
        self.disconnect(server_id).await;
        if let Err(err) = self.forget_sign_in(server_id).await {
            tracing::warn!(server_id, error = %err, "could not delete MCP OAuth credentials");
        }
        if let Ok(session) = self.auth_session(server_id) {
            session.close().await;
        }
        self.inner.gate.revoke_always_allow_for_server(server_id);
        self.inner.servers().retain(|s| s.config.id != server_id);
        self.inner.bump();
    }

    /// Enables or disables a server. Disabling disconnects it and denies its
    /// pending tool calls; enabling does not connect (call [`Self::connect`]).
    pub async fn set_enabled(&self, server_id: &str, enabled: bool) -> McpResult<()> {
        {
            let mut servers = self.inner.servers();
            let entry = servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .ok_or_else(|| McpError::NotConnected(format!("unknown server `{server_id}`")))?;
            entry.config.enabled = enabled;
        }
        if !enabled {
            self.disconnect(server_id).await;
        }
        self.inner.bump();
        Ok(())
    }

    /// Connects an enabled server: handshake plus tool discovery.
    pub async fn connect(&self, server_id: &str) -> McpResult<()> {
        if self.inner.is_builtin_server(server_id) {
            return Err(McpError::InvalidConfig(format!(
                "server id `{server_id}` is reserved for built-in tools"
            )));
        }
        let (config, auth, previous, known_legacy) = {
            let mut servers = self.inner.servers();
            let entry = servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .ok_or_else(|| McpError::NotConnected(format!("unknown server `{server_id}`")))?;
            if !entry.config.enabled {
                return Err(McpError::InvalidConfig(format!(
                    "server `{server_id}` is disabled"
                )));
            }
            if entry.connecting {
                return Err(McpError::Protocol(
                    "a connection attempt is in progress".into(),
                ));
            }
            entry.connecting = true;
            entry.last_error = None;
            (
                entry.config.clone(),
                entry.auth.clone(),
                entry.client.take(),
                entry.known_legacy,
            )
        };
        self.inner.bump();
        if let Some(previous) = previous {
            previous.close().await;
        }
        let result = McpClient::connect_interactive(
            &config,
            self.inner.options,
            auth,
            self.inner.elicitations.clone(),
            known_legacy,
        )
        .await;
        let outcome = {
            let mut servers = self.inner.servers();
            match servers.iter_mut().find(|s| s.config.id == server_id) {
                None => result.map(|client| Some((client, false))),
                Some(entry) => {
                    entry.connecting = false;
                    match result {
                        Ok(client) if entry.config.enabled && entry.config == config => {
                            entry.client = Some(Arc::clone(&client));
                            entry.consecutive_failures = 0;
                            entry.known_legacy = client.is_legacy();
                            Ok(Some((client, true)))
                        }
                        Ok(client) => Ok(Some((client, false))),
                        Err(err) => {
                            entry.consecutive_failures =
                                entry.consecutive_failures.saturating_add(1);
                            entry.last_error = Some(err.to_string());
                            Err(err)
                        }
                    }
                }
            }
        };
        if let Ok(Some((ref client, true))) = outcome {
            self.inner
                .gate
                .reconcile_server_tools(server_id, &client.tools());
        }
        self.inner.bump();
        match outcome {
            Ok(Some((client, true))) => {
                self.forward_changes(server_id.to_owned(), &client);
                Ok(())
            }
            Ok(Some((client, false))) => {
                client.close().await;
                Err(McpError::Closed("server changed while connecting".into()))
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Connects every enabled server concurrently; returns per-server errors.
    pub async fn connect_all_enabled(&self) -> Vec<(String, McpError)> {
        let ids: Vec<String> = self
            .inner
            .servers()
            .iter()
            .filter(|s| s.config.enabled)
            .map(|s| s.config.id.clone())
            .collect();
        let results = futures::future::join_all(ids.iter().map(|id| self.connect(id))).await;
        ids.into_iter()
            .zip(results)
            .filter_map(|(id, r)| r.err().map(|e| (id, e)))
            .collect()
    }

    /// Disconnects a server and denies its pending tool calls.
    pub async fn disconnect(&self, server_id: &str) {
        let client = {
            let mut servers = self.inner.servers();
            servers
                .iter_mut()
                .find(|s| s.config.id == server_id)
                .and_then(|entry| {
                    entry.last_error = None;
                    entry.client.take()
                })
        };
        self.inner
            .gate
            .cancel_where("server disconnected", |r| r.server_id == server_id);
        if let Some(client) = client {
            client.close().await;
        }
        self.inner.bump();
    }

    /// Denies all pending approvals, drops untaken cancelled-after-start
    /// records, and disconnects every server.
    pub async fn shutdown(&self) {
        self.cancel_all_pending("shutting down");
        self.inner.gate.clear_cancelled_after_start();
        let ids: Vec<String> = self
            .inner
            .servers()
            .iter()
            .map(|s| s.config.id.clone())
            .collect();
        futures::future::join_all(ids.iter().map(|id| self.disconnect(id))).await;
    }

    fn forward_changes(&self, server_id: String, client: &Arc<McpClient>) {
        let mut rx = client.subscribe();
        if let Some(reason) = client.closed_reason() {
            self.inner
                .gate
                .cancel_where(&format!("server disconnected: {reason}"), |r| {
                    r.server_id == server_id
                });
            self.inner.bump();
            return;
        }
        let inner = Arc::downgrade(&self.inner);
        let weak_client = Arc::downgrade(client);
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let Some(inner) = inner.upgrade() else { break };
                if let Some(client) = weak_client.upgrade() {
                    if let Some(reason) = client.closed_reason() {
                        inner
                            .gate
                            .cancel_where(&format!("server disconnected: {reason}"), |r| {
                                r.server_id == server_id
                            });
                    } else {
                        inner
                            .gate
                            .reconcile_server_tools(&server_id, &client.tools());
                    }
                }
                inner.bump();
            }
        });
        // The background prompt and resource listing may have finished before
        // `rx` existed, in which case nothing above would announce it.
        if client.catalog() != McpCatalog::default() {
            self.inner.bump();
        }
    }

    // ---- inspection --------------------------------------------------------

    /// Configured servers with their live status.
    ///
    /// Every returned [`McpServerConfig`] is passed through
    /// [`McpServerConfig::redacted_for_ui`] so plaintext env values, HTTP auth
    /// headers, and URL credentials/query/fragment tokens never escape into UI
    /// state or serializable events.
    #[must_use]
    pub fn servers(&self) -> Vec<(McpServerConfig, McpServerStatus)> {
        self.inner
            .servers()
            .iter()
            .map(|s| (s.config.redacted_for_ui(), s.status()))
            .collect()
    }

    /// The name of a server and why it cannot be started, if parts of it are missing.
    #[must_use]
    pub fn missing_parts_reason(&self, server_id: &str) -> Option<(String, String)> {
        let servers = self.inner.servers();
        // Not through `servers()`, which also replaces a query that is known.
        let config = &servers.iter().find(|s| s.config.id == server_id)?.config;
        Some((
            config.name.clone(),
            config.transport.missing_parts_reason()?,
        ))
    }

    /// Returns `true` if this server is registered with exactly this definition,
    /// credentials included. Lets callers skip a disruptive [`Self::upsert_server`]
    /// without reading credentials back out of the manager.
    #[must_use]
    pub fn has_exact_config(&self, config: &McpServerConfig) -> bool {
        self.inner.servers().iter().any(|s| s.config == *config)
    }

    /// Status of one server.
    #[must_use]
    pub fn status(&self, server_id: &str) -> Option<McpServerStatus> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map(ServerEntry::status)
    }

    /// Tools of every enabled, connected server.
    #[must_use]
    pub fn tools(&self) -> Vec<McpToolSpec> {
        self.inner
            .servers()
            .iter()
            .filter(|s| s.config.enabled)
            .filter_map(ServerEntry::live_client)
            .flat_map(|c| c.tools())
            .collect()
    }

    /// Prompts and resources of every enabled, connected server.
    #[must_use]
    pub fn catalog(&self) -> McpCatalog {
        let mut merged = McpCatalog::default();
        for entry in self.inner.servers().iter().filter(|s| s.config.enabled) {
            let Some(client) = entry.live_client() else {
                continue;
            };
            let mut catalog = client.catalog();
            for failure in &mut catalog.list_failures {
                // Scrub before shortening, so that no part of a secret is left.
                failure.error = single_line_label(
                    &scrub_server_secrets(&entry.config, &failure.error),
                    MAX_FAILURE_TEXT_BYTES,
                );
            }
            merged.list_failures.append(&mut catalog.list_failures);
            merged.prompts.extend(catalog.prompts);
            merged.resources.extend(catalog.resources);
            merged.resource_templates.extend(catalog.resource_templates);
            merged
                .completion_server_ids
                .extend(catalog.completion_server_ids);
        }
        merged
    }

    /// Configured display name of a server, falling back to its id.
    #[must_use]
    pub fn server_label(&self, server_id: &str) -> String {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map(|s| s.config.name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| server_id.to_owned())
    }

    /// Error text as one short line with the server's configured credentials
    /// removed, safe for UI state and events.
    #[must_use]
    pub fn describe_error(&self, server_id: &str, err: &McpError) -> String {
        let text = err.to_string();
        let scrubbed = self
            .inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or_else(|| text.clone(), |s| scrub_server_secrets(&s.config, &text));
        // Scrub before shortening, so that no part of a secret is left.
        single_line_label(&scrubbed, MAX_FAILURE_TEXT_BYTES)
    }

    /// Recent diagnostics (e.g. stderr tail) for a server.
    #[must_use]
    pub fn diagnostics(&self, server_id: &str) -> Vec<String> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(|s| s.client.as_ref().map(|c| c.diagnostics()))
            .unwrap_or_default()
    }

    /// Number of consecutive transport/protocol failures recorded for a server.
    #[must_use]
    pub fn consecutive_failures(&self, server_id: &str) -> u32 {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or(0, |s| s.consecutive_failures)
    }

    async fn record_health(&self, server_id: &str, health: CallHealth) {
        let to_close: Option<Arc<McpClient>> = {
            let mut servers = self.inner.servers();
            let Some(entry) = servers.iter_mut().find(|s| s.config.id == server_id) else {
                return;
            };
            match health {
                CallHealth::Healthy => {
                    entry.consecutive_failures = 0;
                    None
                }
                CallHealth::Unavailable => {
                    // The reason can hold a response body, which may repeat what
                    // the user entered in a form.
                    tracing::debug!(server = %server_id, "mcp server unavailable");
                    None
                }
                CallHealth::FatalFailure(reason) => {
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    entry.last_error = Some(reason);
                    entry.client.take()
                }
                CallHealth::TransientFailure(reason) => {
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    if entry.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        entry.last_error = Some(format!(
                            "disconnected after {} consecutive failures (last: {reason})",
                            entry.consecutive_failures
                        ));
                        entry.client.take()
                    } else {
                        None
                    }
                }
            }
        };
        if let Some(client) = to_close {
            self.inner
                .gate
                .cancel_where("server disconnected after fatal error", |r| {
                    r.server_id == server_id
                });
            client.close().await;
            self.inner.bump();
        }
    }

    /// Re-fetches the tool list from a connected server and revokes any
    /// `Always allow` grants whose tool disappeared or whose definition
    /// ([`McpToolSpec::approval_binding`]) changed.
    pub async fn refresh_tools(&self, server_id: &str) -> McpResult<Vec<McpToolSpec>> {
        let client = self
            .inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .and_then(ServerEntry::live_client)
            .cloned()
            .ok_or_else(|| McpError::NotConnected(server_id.to_owned()))?;
        match client.refresh_tools().await {
            Ok(tools) => {
                self.inner.gate.reconcile_server_tools(server_id, &tools);
                self.record_health(server_id, CallHealth::Healthy).await;
                self.inner.bump();
                Ok(tools)
            }
            Err(err) => {
                self.record_health(server_id, CallHealth::of_error(&err))
                    .await;
                Err(err)
            }
        }
    }

    // ---- prompts and resources ---------------------------------------------
    //
    // These are only sent for an explicit user action in the composer, never for
    // a model request, so they do not go through the tool approval gate.

    fn enabled_client(&self, server_id: &str) -> McpResult<Arc<McpClient>> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id && s.config.enabled)
            .and_then(ServerEntry::live_client)
            .cloned()
            .ok_or_else(|| McpError::NotConnected(server_id.to_owned()))
    }

    async fn record_result<T>(&self, server_id: &str, result: &McpResult<T>) {
        let health = result
            .as_ref()
            .map_or_else(health_for_error, |_| CallHealth::Healthy);
        self.record_health(server_id, health).await;
    }

    /// Expands a prompt the user picked.
    pub async fn get_prompt(
        &self,
        server_id: &str,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> McpResult<McpParts<McpPromptMessage>> {
        let client = self.enabled_client(server_id)?;
        let timeout = self.call_timeout_for_server(server_id);
        let result = client.get_prompt(name, arguments, timeout).await;
        self.record_result(server_id, &result).await;
        result
    }

    /// Reads a resource the user picked.
    pub async fn read_resource(
        &self,
        server_id: &str,
        uri: &str,
    ) -> McpResult<McpParts<McpResourceContent>> {
        let client = self.enabled_client(server_id)?;
        let timeout = self.call_timeout_for_server(server_id);
        let result = client.read_resource(uri, timeout).await;
        self.record_result(server_id, &result).await;
        result
    }

    /// Fetches suggestions for an argument the user is typing.
    ///
    /// Failures do not count against the server's health: suggestions are
    /// optional and requested as often as the user pauses typing.
    pub async fn complete_argument(
        &self,
        server_id: &str,
        reference: &McpCompletionRef,
        argument_name: &str,
        value: &str,
        context: &BTreeMap<String, String>,
    ) -> McpResult<Vec<String>> {
        self.enabled_client(server_id)?
            .complete_argument(reference, argument_name, value, context)
            .await
    }

    // ---- server-scoped always-allow policy --------------------------------

    /// Grants or revokes `Always allow` strictly for `(server_id, tool_name)`.
    ///
    /// When enabling (`allowed = true`), the server must be enabled and
    /// connected and must currently expose `tool_name`; the grant is bound to
    /// the tool's live [`McpToolSpec::approval_binding`] and is automatically
    /// invalidated if the server is reconfigured, removed, or changes the
    /// tool's schemas, title or annotations.
    pub fn set_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        allowed: bool,
    ) -> Result<(), ApprovalError> {
        if !allowed {
            if self.inner.gate.revoke_tool_always(server_id, tool_name) {
                self.inner.bump();
            }
            return Ok(());
        }
        let definition = self.live_tool_schema(server_id, tool_name)?;
        self.grant_always_allow(server_id, tool_name, &definition)
            .map(|_| ())
    }

    /// Records a new user decision to always allow `(server_id, tool_name)` and
    /// returns the [`McpToolSpec::saved_grant_binding`] of exactly the tool and
    /// server it was given for, so the caller can persist a fingerprint of it.
    ///
    /// `shown_definition` is the [`McpToolSpec::approval_binding`] the user
    /// decided on. If the live tool differs, nothing is granted and
    /// [`ApprovalError::DefinitionChanged`] is returned.
    pub fn grant_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        shown_definition: &Value,
    ) -> Result<Value, ApprovalError> {
        let binding = {
            // Held until the grant is recorded. A server edit then either makes
            // this fail or revokes the grant, and never leaves it active for the
            // new definition.
            let servers = self.inner.servers();
            let (definition, binding) = self.grant_bindings_in(&servers, server_id, tool_name)?;
            if definition != *shown_definition {
                return Err(ApprovalError::DefinitionChanged {
                    server: server_id.to_owned(),
                    tool: tool_name.to_owned(),
                });
            }
            self.inner
                .gate
                .allow_tool_always(server_id, tool_name, Some(definition));
            binding
        };
        self.inner.bump();
        Ok(binding)
    }

    /// Re-applies a grant saved earlier, only if `is_approved` accepts the
    /// current [`McpToolSpec::saved_grant_binding`] of the tool.
    ///
    /// The definition that is checked is the one the grant is bound to, so
    /// neither the tool nor its server can change in between. Returns
    /// `Ok(false)` when the saved grant is stale: the binding was rejected, the
    /// connected server no longer has the tool, or the grant was already revoked
    /// by drift. Any active grant is then revoked, and only
    /// [`Self::grant_always_allow`] can bring it back. Returns `Err` when the
    /// server is not available, so nothing could be checked.
    pub fn restore_always_allow(
        &self,
        server_id: &str,
        tool_name: &str,
        is_approved: impl FnOnce(&Value) -> bool,
    ) -> Result<bool, ApprovalError> {
        let Some(key) = ToolAllowKey::new(server_id, tool_name) else {
            return Ok(false);
        };
        let (is_current, changed) = {
            // Held for the same reason as in `grant_always_allow`.
            let servers = self.inner.servers();
            let approved_binding = match self.grant_bindings_in(&servers, server_id, tool_name) {
                Ok((schema, binding)) => is_approved(&binding).then_some(schema),
                Err(ApprovalError::UnknownTool { .. }) => None,
                Err(err) => return Err(err),
            };
            match approved_binding {
                Some(binding) => {
                    let restored = self.inner.gate.restore_tool_always(key, binding);
                    (restored.is_some(), restored == Some(true))
                }
                None => (false, self.inner.gate.revoke_tool_for_drift(key)),
            }
        };
        if changed {
            self.inner.bump();
        }
        Ok(is_current)
    }

    /// Transitions `tool_call_id` from `Pending → Approved` and grants
    /// server-scoped, schema-bound `Always allow` for that call's
    /// `(server_id, tool_name)`.
    pub fn approve_and_always_allow(
        &self,
        tool_call_id: ToolCallId,
    ) -> Result<ToolCallRecord, ApprovalError> {
        let pending = self
            .inner
            .gate
            .get(tool_call_id)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        let schema = self.live_tool_schema(&pending.server_id, &pending.tool_name)?;
        let approved = self.inner.gate.approve(tool_call_id)?;
        self.inner
            .gate
            .allow_tool_always(&approved.server_id, &approved.tool_name, Some(schema));
        self.inner.bump();
        Ok(approved)
    }

    /// Revokes `Always allow` for `(server_id, tool_name)`.
    pub fn revoke_always_allow(&self, server_id: &str, tool_name: &str) -> bool {
        let removed = self.inner.gate.revoke_tool_always(server_id, tool_name);
        if removed {
            self.inner.bump();
        }
        removed
    }

    /// Revokes all `Always allow` grants belonging to `server_id`.
    pub fn revoke_always_allow_for_server(&self, server_id: &str) -> usize {
        let removed = self.inner.gate.revoke_always_allow_for_server(server_id);
        if removed > 0 {
            self.inner.bump();
        }
        removed
    }

    /// Returns whether `(server_id, tool_name)` currently has a valid
    /// `Always allow` grant matching the connected server's live tool schema.
    #[must_use]
    pub fn is_always_allowed(&self, server_id: &str, tool_name: &str) -> bool {
        let Ok(schema) = self.live_tool_schema(server_id, tool_name) else {
            return false;
        };
        self.inner
            .gate
            .is_always_allowed(server_id, tool_name, Some(&schema))
    }

    /// Lists all active `(server_id, tool_name)` `Always allow` grants.
    #[must_use]
    pub fn always_allowed_tools(&self) -> Vec<ToolAllowKey> {
        self.inner.gate.always_allowed_tools()
    }

    /// Lists all active `Always allow` grants in canonical
    /// `"{server_id}::{tool_name}"` format.
    #[must_use]
    pub fn always_allowed_canonical_keys(&self) -> Vec<String> {
        self.inner.gate.always_allowed_canonical_keys()
    }

    /// Returns the effective per-call tool timeout configured for `server_id`,
    /// falling back to [`DEFAULT_CALL_TIMEOUT`] when the server is unknown or
    /// has no custom override.
    #[must_use]
    pub fn call_timeout_for_server(&self, server_id: &str) -> Duration {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id)
            .map_or(DEFAULT_CALL_TIMEOUT, |s| {
                Duration::from_secs(s.config.effective_tool_timeout_secs())
            })
    }

    // ---- approval gate -----------------------------------------------------

    /// Current [`McpToolSpec::approval_binding`] of a built-in tool or of a tool on an enabled,
    /// connected server.
    fn live_tool_schema(&self, server_id: &str, tool_name: &str) -> Result<Value, ApprovalError> {
        self.live_tool(server_id, tool_name)
            .map(|spec| spec.approval_binding())
    }

    /// A built-in tool or a tool on an enabled, connected server.
    fn live_tool(&self, server_id: &str, tool_name: &str) -> Result<McpToolSpec, ApprovalError> {
        if self.inner.is_builtin_server(server_id) {
            return self
                .inner
                .builtin_tools
                .iter()
                .find(|t| t.server_id == server_id && t.name == tool_name)
                .cloned()
                .ok_or_else(|| ApprovalError::UnknownTool {
                    server: server_id.to_owned(),
                    tool: tool_name.to_owned(),
                });
        }
        let (_, spec, _) = self.callable_tool_with_timeout(server_id, tool_name)?;
        Ok(spec)
    }

    /// What an active and a saved `Always allow` grant for a tool are bound to.
    ///
    /// A built-in tool has no transport, so its saved binding holds only the
    /// tool and can never equal that of a tool on an MCP server.
    fn grant_bindings_in(
        &self,
        servers: &[ServerEntry],
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Value, Value), ApprovalError> {
        if self.inner.is_builtin_server(server_id) {
            let schema = self.live_tool_schema(server_id, tool_name)?;
            let binding = serde_json::json!({ "tool": schema });
            return Ok((schema, binding));
        }
        let (entry, _, spec) = callable_tool_in(servers, server_id, tool_name)?;
        let binding = spec.saved_grant_binding(&entry.config.transport);
        Ok((spec.approval_binding(), binding))
    }

    fn callable_tool_with_timeout(
        &self,
        server_id: &str,
        tool_name: &str,
    ) -> Result<(Arc<McpClient>, McpToolSpec, Option<Duration>), ApprovalError> {
        let servers = self.inner.servers();
        let (entry, client, spec) = callable_tool_in(&servers, server_id, tool_name)?;
        let server_timeout = entry.config.tool_timeout_secs.map(|secs| {
            Duration::from_secs(secs.clamp(MIN_MCP_TOOL_TIMEOUT_SECS, MAX_MCP_TOOL_TIMEOUT_SECS))
        });
        Ok((Arc::clone(client), spec, server_timeout))
    }

    /// Registers a model-initiated call as `Pending` (or immediately `Approved`
    /// if a matching server-scoped, schema-bound `Always allow` grant exists).
    ///
    /// The tool must exist on an enabled, connected server and the arguments
    /// must be a JSON object of at most 256 KiB and nesting depth 32. Nothing
    /// is sent to the server.
    pub fn request_approval(&self, record: ToolCallRecord) -> Result<ToolCallId, ApprovalError> {
        let schema = self.live_tool_schema(&record.server_id, &record.tool_name)?;
        let outcome = self
            .inner
            .gate
            .register_with_policy(None, record, Some(&schema), &[])?;
        if outcome.revoked_stale_allow {
            self.inner.bump();
        }
        Ok(outcome.id)
    }

    /// Registers a model-initiated call as `Pending` (or immediately `Approved`
    /// if a matching server-scoped, schema-bound `Always allow` grant exists),
    /// scoped to `conversation_id` so stopping generation in one conversation
    /// never cancels pending calls in another.
    pub fn request_approval_for_conversation(
        &self,
        conversation_id: ConversationId,
        record: ToolCallRecord,
    ) -> Result<ToolCallId, ApprovalError> {
        self.request_approval_beside_outside_text(conversation_id, record, &[])
    }

    /// Like [`Self::request_approval_for_conversation`], for a request to the model
    /// that held text of `outside_origins`.
    ///
    /// Such text may have caused the call. If there is any, an `Always allow` grant
    /// does not approve the call, except as
    /// [`McpToolSpec::keeps_grant_beside_outside_text`] says. The grant itself stays,
    /// and [`ToolCallRecord::grant_suspended_by`] of the pending call says why the
    /// user is asked.
    pub fn request_approval_beside_outside_text(
        &self,
        conversation_id: ConversationId,
        record: ToolCallRecord,
        outside_origins: &[TextOrigin],
    ) -> Result<ToolCallId, ApprovalError> {
        // One spec for both, so the hints that keep the grant active are the ones that
        // it is checked against. The built-in web tools have no hints: they send a query
        // or an address out.
        let spec = self.live_tool(&record.server_id, &record.tool_name)?;
        let schema = spec.approval_binding();
        let suspended_by: &[TextOrigin] = if spec.keeps_grant_beside_outside_text() {
            &[]
        } else {
            outside_origins
        };
        let outcome = self.inner.gate.register_with_policy(
            Some(conversation_id),
            record,
            Some(&schema),
            suspended_by,
        )?;
        if outcome.revoked_stale_allow {
            self.inner.bump();
        }
        Ok(outcome.id)
    }

    /// `Pending → Approved`. Rejects unknown or already-decided ids.
    pub fn approve(&self, tool_call_id: ToolCallId) -> Result<ToolCallRecord, ApprovalError> {
        self.inner.gate.approve(tool_call_id)
    }

    /// `Pending → Denied { reason }`. Rejects unknown or already-decided ids.
    pub fn deny(
        &self,
        tool_call_id: ToolCallId,
        reason: impl Into<String>,
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.inner.gate.deny(tool_call_id, reason)
    }

    /// Denies every still-pending call (e.g. application shutdown).
    pub fn cancel_all_pending(&self, reason: &str) -> usize {
        self.inner.gate.cancel_all_pending(reason)
    }

    /// Takes the audit record for a `tools/call` that was dropped after it
    /// started. `None` when the call was still waiting for approval.
    ///
    /// The record is [`shale_core::ToolApprovalState::Cancelled`], not
    /// `Denied`, and its output is
    /// [`shale_core::CANCELLED_AFTER_START_MESSAGE`].
    #[must_use]
    pub fn take_cancelled_after_start(&self, tool_call_id: ToolCallId) -> Option<ToolCallRecord> {
        self.inner.gate.take_cancelled_after_start(tool_call_id)
    }

    /// Removes a call that [`Self::await_and_execute`] has not started.
    ///
    /// Stop can win after an auto-approved call is registered and before that
    /// future is polled. [`Self::deny`] rejects an already-approved id, so the
    /// entry is removed here and never dispatched.
    pub fn discard_unstarted(&self, tool_call_id: ToolCallId) {
        self.inner.gate.discard_if_not_started(tool_call_id);
    }

    /// Denies every still-pending call scoped to `conversation_id`, leaving
    /// pending calls in all other conversations untouched.
    pub fn cancel_pending_for_conversation(
        &self,
        conversation_id: ConversationId,
        reason: &str,
    ) -> usize {
        self.inner
            .gate
            .cancel_pending_for_conversation(conversation_id, reason)
    }

    /// Waits for the user's decision and, when approved, runs `permit` and then re-checks
    /// the authorization under the gate's lock right before dispatch.
    async fn await_decision(
        &self,
        tool_call_id: ToolCallId,
        permit: impl Future<Output = Result<(), String>>,
    ) -> Result<DecidedCall<'_>, ApprovalError> {
        let gate = &self.inner.gate;
        let receiver = gate.take_receiver(tool_call_id)?;
        let mut guard = DiscardOnDrop {
            gate,
            id: tool_call_id,
            armed: true,
            started: false,
        };
        match receiver.await {
            Ok(Decision::Approved) => {}
            Ok(Decision::Denied(_)) | Err(_) => {
                let record = gate
                    .finish_denied(tool_call_id, "cancelled")
                    .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
                guard.armed = false;
                return Ok(DecidedCall::Denied(Box::new(record)));
            }
        }
        if let Err(reason) = permit.await {
            let record = gate
                .finish_refused(tool_call_id, &reason)
                .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
            guard.armed = false;
            return Ok(DecidedCall::Denied(Box::new(record)));
        }
        let (record, auto_approved_schema) =
            match gate.authorize_execution_with_schema(tool_call_id) {
                Ok(authorized) => authorized,
                Err(withdrawn @ ApprovalError::GrantWithdrawn(_)) => {
                    let record = gate
                        .get(tool_call_id)
                        .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
                    // The grant may be gone because its server is. A call that cannot
                    // run is dropped with that error instead of asking about it.
                    self.live_tool_schema(&record.server_id, &record.tool_name)?;
                    guard.armed = false;
                    return Err(withdrawn);
                }
                Err(err) => return Err(err),
            };
        Ok(DecidedCall::Authorized {
            guard,
            record: Box::new(record),
            auto_approved_schema,
        })
    }

    /// Waits for the user's decision on a built-in tool call and, only when it
    /// is approved, runs `execute` with the authorized record.
    ///
    /// Denial, a withdrawn grant, single execution, and cancellation behave exactly as in
    /// [`Self::await_and_execute`].
    pub async fn await_and_execute_builtin<F, Fut>(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        execute: F,
    ) -> Result<ToolCallRecord, ApprovalError>
    where
        F: FnOnce(ToolCallRecord) -> Fut,
        Fut: Future<Output = ToolCallOutput>,
    {
        let permitted = std::future::ready(Ok(()));
        let (mut guard, record) = match self.await_decision(tool_call_id, permitted).await? {
            DecidedCall::Denied(record) => return Ok(*record),
            DecidedCall::Authorized { guard, record, .. } => (guard, *record),
        };
        if !self.inner.is_builtin_server(&record.server_id) {
            return Err(ApprovalError::UnknownServer(record.server_id));
        }
        guard.started = true;
        let output = tokio::time::timeout(timeout.min(MAX_CALL_TIMEOUT), execute(record))
            .await
            .unwrap_or_else(|_| error_output("tool call timed out"));
        let finished = self
            .inner
            .gate
            .finish(tool_call_id, output)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        guard.armed = false;
        Ok(finished)
    }

    /// Waits for the user's decision on `tool_call_id` and acts on it.
    ///
    /// * Denied → returns the record with the `"User denied this tool call"`
    ///   error output; the server is never contacted.
    /// * Approved → re-validates the approval under the gate's lock, verifies
    ///   any auto-approved tool definition has not changed, runs `tools/call` with
    ///   the server's configured `tool_timeout_secs` (falling back to `timeout`,
    ///   clamped to 10 minutes), and returns the completed record.
    /// * Approved only by an `Always allow` grant that has been withdrawn since
    ///   → [`ApprovalError::GrantWithdrawn`]. Nothing was sent and the call is
    ///   pending again: ask the user, then call this again with the same id.
    ///
    /// Dropping the future before `tools/call` is sent discards the call.
    /// Dropping it after dispatch sends `notifications/cancelled` with reason
    /// `"user cancelled"` and stores a cancelled-after-start record for
    /// [`Self::take_cancelled_after_start`]. That record is not `Denied`.
    pub async fn await_and_execute(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
    ) -> Result<ToolCallRecord, ApprovalError> {
        self.await_and_execute_if(tool_call_id, timeout, std::future::ready(Ok(())), || {})
            .await
    }

    /// Like [`Self::await_and_execute`], but runs `permit` once the call is approved and before
    /// anything is sent. `Err(reason)` returns the call as denied with that reason, whether the
    /// user or an `Always allow` grant approved it. Calls `on_authorized` when the wait for the
    /// decision is over and the tool is about to run.
    pub async fn await_and_execute_if(
        &self,
        tool_call_id: ToolCallId,
        timeout: Duration,
        permit: impl Future<Output = Result<(), String>>,
        on_authorized: impl FnOnce(),
    ) -> Result<ToolCallRecord, ApprovalError> {
        let gate = &self.inner.gate;
        let (mut guard, record, auto_approved_schema) =
            match self.await_decision(tool_call_id, permit).await? {
                DecidedCall::Denied(record) => return Ok(*record),
                DecidedCall::Authorized {
                    guard,
                    record,
                    auto_approved_schema,
                } => (guard, *record, auto_approved_schema),
            };
        on_authorized();
        let output: ToolCallOutput = match self
            .callable_tool_with_timeout(&record.server_id, &record.tool_name)
        {
            Ok((client, tool_spec, server_timeout)) => {
                if let Some(expected_schema) = auto_approved_schema
                    && tool_spec.approval_binding() != expected_schema
                {
                    if let Some(key) = ToolAllowKey::new(&*record.server_id, &*record.tool_name) {
                        gate.revoke_tool_for_drift(key);
                    }
                    self.inner.bump();
                    error_output("tool call aborted: tool definition changed after auto-approval")
                } else {
                    let effective_timeout = server_timeout
                        .unwrap_or(timeout)
                        .clamp(Duration::from_millis(1), MAX_CALL_TIMEOUT);
                    let context = CallContext {
                        tool_name: record.tool_name.clone(),
                        conversation_id: gate.conversation_of(tool_call_id),
                    };
                    guard.started = true;
                    let (out, health) = client
                        .call_tool_checked(
                            &context,
                            record.arguments.clone(),
                            effective_timeout,
                            tool_spec.output_schema.as_ref(),
                        )
                        .await;
                    // Leave `started` set across `record_health`. A fatal call
                    // awaits `client.close()`, and dropping there must stay
                    // Cancelled rather than fall through to a denial.
                    self.record_health(&record.server_id, health).await;
                    out
                }
            }
            Err(err) => error_output(format!("tool call failed: {err}")),
        };
        let finished = gate
            .finish(tool_call_id, output)
            .ok_or(ApprovalError::UnknownToolCall(tool_call_id))?;
        guard.armed = false;
        Ok(finished)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_to_visit_is_an_answer_of_a_healthy_server() {
        let page = McpError::UrlElicitationRequired {
            message: "Sign in first".to_owned(),
            data: None,
        };
        assert!(matches!(health_for_error(&page), CallHealth::Healthy));
        assert!(matches!(
            health_for_error(&McpError::Timeout(Duration::from_secs(1))),
            CallHealth::TransientFailure(_)
        ));
    }
}
