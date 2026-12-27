//! Adds, connects and removes servers, and records their health.

use std::sync::Arc;

use shale_core::mcp::{REDACTED_PLACEHOLDER, redact_url};
use shale_core::mcp_credentials::{arg_credentials, url_path_credentials};
use shale_core::{McpCatalog, McpServerConfig, McpTransport};

use crate::client::{CallHealth, McpClient};
use crate::error::{McpError, McpResult};
use crate::redact::SecretScrubber;

use super::{Inner, MAX_CONSECUTIVE_FAILURES, McpManager, ServerEntry};

/// Clears [`ServerEntry::connecting`] when a [`McpManager::connect`] future is
/// cancelled or panics before its finalization block runs.
///
/// The guard only clears the slot when it still holds this attempt's id, so a
/// dropped stale attempt can never clear a newer attempt started after
/// `upsert_server` or `remove_server`.
struct ConnectGuard<'a> {
    inner: &'a Inner,
    server_id: &'a str,
    attempt: u64,
    armed: bool,
}

impl ConnectGuard<'_> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConnectGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let cleared = {
            let mut servers = self.inner.servers();
            match servers.iter_mut().find(|s| s.config.id == self.server_id) {
                Some(entry) if entry.connecting == Some(self.attempt) => {
                    entry.connecting = None;
                    true
                }
                _ => false,
            }
        };
        if cleared {
            self.inner.bump();
        }
    }
}

/// Scrubs configured secret env values, argument credentials, HTTP header
/// values, and URL path / query / fragment / userinfo credentials from server
/// error strings before they reach UI state or events.
pub(super) fn scrub_server_secrets(config: &McpServerConfig, text: &str) -> String {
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
pub(super) const MAX_FAILURE_TEXT_BYTES: usize = 300;

/// Whether a failed request means the connection itself is unhealthy.
pub(super) fn health_for_error(err: &McpError) -> CallHealth {
    match err {
        // The server answered; it just rejected the request.
        McpError::Rpc { .. } | McpError::UrlElicitationRequired { .. } => CallHealth::Healthy,
        _ => CallHealth::of_error(err),
    }
}

impl McpManager {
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
                entry.connecting = None;
                entry.last_error = None;
                entry.consecutive_failures = 0;
                entry.known_legacy = false;
            } else {
                servers.push(ServerEntry {
                    config,
                    auth,
                    client: None,
                    connecting: None,
                    last_error: None,
                    consecutive_failures: 0,
                    known_legacy: false,
                });
            }
        }
        self.inner.bump();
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
        let (config, auth, previous, known_legacy, attempt, mut connect_guard) = {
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
            if entry.connecting.is_some() {
                return Err(McpError::Protocol(
                    "a connection attempt is in progress".into(),
                ));
            }
            // Clone before arming the guard so no allocation runs while both
            // `servers` and an armed `ConnectGuard` are live on the stack.
            let config = entry.config.clone();
            let auth = entry.auth.clone();
            let previous = entry.client.take();
            let known_legacy = entry.known_legacy;
            let attempt = self.inner.next_connect_attempt();
            entry.connecting = Some(attempt);
            entry.last_error = None;
            let guard = ConnectGuard {
                inner: &self.inner,
                server_id,
                attempt,
                armed: true,
            };
            (config, auth, previous, known_legacy, attempt, guard)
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
        let mut updated = false;
        let outcome = {
            let mut servers = self.inner.servers();
            let outcome = match servers.iter_mut().find(|s| s.config.id == server_id) {
                Some(entry) if entry.connecting == Some(attempt) => {
                    entry.connecting = None;
                    updated = true;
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
                _ => result.map(|client| Some((client, false))),
            };
            connect_guard.disarm();
            outcome
        };
        if let Ok(Some((ref client, true))) = outcome {
            self.inner
                .gate
                .reconcile_server_tools(server_id, &client.tools());
        }
        if updated {
            self.inner.bump();
        }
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

    pub(super) async fn record_health(&self, server_id: &str, health: CallHealth) {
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

    // ---- prompts and resources ---------------------------------------------
    //
    // These are only sent for an explicit user action in the composer, never for
    // a model request, so they do not go through the tool approval gate.

    pub(super) fn enabled_client(&self, server_id: &str) -> McpResult<Arc<McpClient>> {
        self.inner
            .servers()
            .iter()
            .find(|s| s.config.id == server_id && s.config.enabled)
            .and_then(ServerEntry::live_client)
            .cloned()
            .ok_or_else(|| McpError::NotConnected(server_id.to_owned()))
    }

    pub(super) async fn record_result<T>(&self, server_id: &str, result: &McpResult<T>) {
        let health = result
            .as_ref()
            .map_or_else(health_for_error, |_| CallHealth::Healthy);
        self.record_health(server_id, health).await;
    }
}
