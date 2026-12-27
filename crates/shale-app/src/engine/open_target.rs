//! Safe engine handling for `shale://` URLs, `file://` URLs, and opened document paths.
//!
//! Nothing opened from an OS URL scheme or "Open With" launch ever auto-sends a
//! prompt, auto-imports a file, or auto-enables/installs an MCP server. Deep-link
//! MCP secrets stay inside [`PendingMcpInstalls`] until the user confirms or
//! cancels; only redacted [`McpInstallProposal`] payloads ever reach the UI.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use shale_core::{
    CoreEvent, ImportFileKind, ImportFileProposal, McpInstallProposal, NotificationLevel,
    OpenTarget, OpenUiAction, ShaleUrlAction, WindowId, parse_open_url, validate_open_file_path,
};
use shale_providers::{ImportedMcpServer, parse_mcp_server_json};
use shale_store::repo::McpServerImport;
use shale_store::{FORMAT_SNIFF_PREFIX_BYTES, detect_import_format};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::EngineState;
use super::mcp::prune_saved_always_allow_for_server;
use super::secret_upgrade::SessionOnly;

/// Maximum unconfirmed `shale://mcp/install` proposals retained in engine memory.
pub(super) const MAX_PENDING_MCP_INSTALLS: usize = 16;

/// Maximum lifetime of an unbound (`window_id: None`) `shale://mcp/install` proposal
/// before automatic eviction, zeroizing transient secrets and freeing its slot.
pub(super) const WINDOWLESS_PENDING_MCP_INSTALL_TTL: Duration = Duration::from_secs(5 * 60);

static NEXT_MCP_INSTALL_PROPOSAL_ID: AtomicU64 = AtomicU64::new(1);

fn next_proposal_id() -> String {
    format!(
        "mcp-install-{}",
        NEXT_MCP_INSTALL_PROPOSAL_ID.fetch_add(1, Ordering::Relaxed)
    )
}

struct PendingMcpInstall {
    window_id: Option<WindowId>,
    /// Set only while `window_id` is `None`; cleared once bound to a live window.
    expires_at: Option<Instant>,
    server: ImportedMcpServer,
}

/// Bounded store of pending MCP install proposals holding transient secret values.
///
/// Every secret field in [`ImportedMcpServer`] is wrapped in [`shale_core::SecretKey`],
/// so dropping an evicted entry immediately volatile-zeroes its secret buffers.
#[derive(Default)]
pub(super) struct PendingMcpInstalls {
    entries: HashMap<String, PendingMcpInstall>,
    /// Wakes [`run_pending_mcp_install_expiry`], which arms no timer while idle.
    changed: Arc<Notify>,
}

impl PendingMcpInstalls {
    fn insert(
        &mut self,
        id: String,
        window_id: Option<WindowId>,
        server: ImportedMcpServer,
    ) -> bool {
        self.insert_at(id, window_id, server, Instant::now())
    }

    fn insert_at(
        &mut self,
        id: String,
        window_id: Option<WindowId>,
        server: ImportedMcpServer,
        now: Instant,
    ) -> bool {
        let evicted = self.evict_expired(now);
        if self.entries.len() >= MAX_PENDING_MCP_INSTALLS {
            if evicted > 0 {
                self.changed.notify_one();
            }
            return false;
        }
        let expires_at = window_id
            .is_none()
            .then(|| now + WINDOWLESS_PENDING_MCP_INSTALL_TTL);
        self.entries.insert(
            id,
            PendingMcpInstall {
                window_id,
                expires_at,
                server,
            },
        );
        if expires_at.is_some() || evicted > 0 {
            self.changed.notify_one();
        }
        true
    }

    fn bind_window(&mut self, id: &str, window_id: WindowId) -> bool {
        self.bind_window_at(id, window_id, Instant::now())
    }

    fn bind_window_at(&mut self, id: &str, window_id: WindowId, now: Instant) -> bool {
        let evicted = self.evict_expired(now);
        let mut bound = false;
        let mut cleared_expiry = false;
        if let Some(entry) = self.entries.get_mut(id)
            && entry.window_id.is_none()
        {
            entry.window_id = Some(window_id);
            cleared_expiry = entry.expires_at.take().is_some();
            bound = true;
        }
        if cleared_expiry || evicted > 0 {
            self.changed.notify_one();
        }
        bound
    }

    fn take(&mut self, id: &str) -> Option<ImportedMcpServer> {
        self.take_at(id, Instant::now())
    }

    fn take_at(&mut self, id: &str, now: Instant) -> Option<ImportedMcpServer> {
        let evicted = self.evict_expired(now);
        let removed = self.entries.remove(id);
        if evicted > 0 || removed.as_ref().is_some_and(|e| e.expires_at.is_some()) {
            self.changed.notify_one();
        }
        removed.map(|entry| entry.server)
    }

    fn drop_for_window(&mut self, window_id: WindowId, drop_unbound: bool) -> usize {
        self.drop_for_window_at(window_id, drop_unbound, Instant::now())
    }

    fn drop_for_window_at(
        &mut self,
        window_id: WindowId,
        drop_unbound: bool,
        now: Instant,
    ) -> usize {
        let before = self.entries.len();
        let mut removed_expiring = false;
        self.entries.retain(|_, entry| {
            let expired = entry.expires_at.is_some_and(|at| at <= now);
            let matches_window =
                entry.window_id == Some(window_id) || (drop_unbound && entry.window_id.is_none());
            let keep = !expired && !matches_window;
            if !keep && entry.expires_at.is_some() {
                removed_expiring = true;
            }
            keep
        });
        if removed_expiring {
            self.changed.notify_one();
        }
        before - self.entries.len()
    }

    /// Drops expired unbound proposals immediately, zeroizing their [`shale_core::SecretKey`]s.
    fn evict_expired(&mut self, now: Instant) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| entry.expires_at.is_none_or(|at| at > now));
        before - self.entries.len()
    }

    fn next_expiry(&self) -> Option<Instant> {
        self.entries.values().filter_map(|e| e.expires_at).min()
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

fn open_target_error_category(err: &shale_core::OpenTargetError) -> &'static str {
    use shale_core::OpenTargetError as E;
    match err {
        E::Empty => "empty",
        E::TooLong { .. } => "too_long",
        E::ControlCharacter => "control_character",
        E::InvalidUrl(_) => "invalid_url",
        E::UnsupportedScheme(_) => "unsupported_scheme",
        E::UnexpectedUserInfo => "unexpected_userinfo",
        E::UnexpectedPort => "unexpected_port",
        E::UnexpectedFragment => "unexpected_fragment",
        E::UnknownAction(_) => "unknown_action",
        E::InvalidPath(_) => "invalid_path",
        E::UnsupportedFileExtension(_) => "unsupported_file_extension",
        E::DuplicateQueryParam(_) => "duplicate_query_param",
        E::UnknownQueryParam(_) => "unknown_query_param",
        E::MissingQueryParam(_) => "missing_query_param",
        E::InvalidQueryValue { .. } => "invalid_query_value",
        E::InvalidEncoding(_) => "invalid_encoding",
    }
}

fn notify_target(
    state: &EngineState,
    window_id: Option<WindowId>,
    level: NotificationLevel,
    title: &str,
    message: String,
) {
    match window_id {
        Some(id) => state.notify_window(id, level, title, message),
        None => state.notify(level, title, message),
    }
}

/// Parses and validates an incoming `shale://` or `file://` URL off the UI thread.
pub(super) async fn handle_open_url(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    raw_url: String,
) {
    let target = match parse_open_url(&raw_url) {
        Ok(target) => target,
        Err(err) => {
            tracing::warn!(
                category = open_target_error_category(&err),
                "rejected incoming open URL"
            );
            notify_target(
                state,
                window_id,
                NotificationLevel::Warning,
                "Link Not Opened",
                format!("Shale ignored that link: {err}"),
            );
            return;
        }
    };

    match target {
        OpenTarget::File(path) => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_import_file(&s, window_id, path).await;
            });
        }
        OpenTarget::Url(ShaleUrlAction::OpenWindow) => {
            state.emit(CoreEvent::OpenUrlActionRequested {
                window_id,
                action: OpenUiAction::OpenWindow,
            });
        }
        OpenTarget::Url(ShaleUrlAction::QuickAsk { prompt }) => {
            state.emit(CoreEvent::OpenUrlActionRequested {
                window_id,
                action: OpenUiAction::QuickAsk { prompt },
            });
        }
        OpenTarget::Url(ShaleUrlAction::NewChat { prompt }) => {
            state.emit(CoreEvent::OpenUrlActionRequested {
                window_id,
                action: OpenUiAction::NewChat { prompt },
            });
        }
        OpenTarget::Url(ShaleUrlAction::OpenConversation { conversation_id }) => {
            state.emit(CoreEvent::OpenUrlActionRequested {
                window_id,
                action: OpenUiAction::OpenConversation { conversation_id },
            });
        }
        OpenTarget::Url(ShaleUrlAction::OpenSettings { tab }) => {
            state.emit(CoreEvent::OpenUrlActionRequested {
                window_id,
                action: OpenUiAction::OpenSettings { tab },
            });
        }
        OpenTarget::Url(ShaleUrlAction::ImportFile { path }) => {
            let s = Arc::clone(state);
            tokio::spawn(async move {
                handle_import_file(&s, window_id, path).await;
            });
        }
        OpenTarget::Url(ShaleUrlAction::InstallMcp { name, config_json }) => {
            propose_mcp_install(state, window_id, &name, &config_json);
        }
    }
}

fn propose_mcp_install(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    name: &str,
    config_json: &str,
) {
    let mut server = match parse_mcp_server_json(name, config_json) {
        Ok(server) => server,
        Err(err) => {
            tracing::warn!(reason = %err, "rejected MCP install link");
            notify_target(
                state,
                window_id,
                NotificationLevel::Warning,
                "MCP Link Rejected",
                format!("Shale refused that MCP install link: {err}"),
            );
            return;
        }
    };
    server.enabled = false;

    let mut secret_names: Vec<String> = server
        .secret_env_vars
        .keys()
        .chain(server.secret_headers.keys())
        .cloned()
        .collect();
    for index in server.secret_args.keys() {
        secret_names.push(format!("argument #{}", index + 1));
    }
    if server.secret_url.is_some() {
        secret_names.push("endpoint URL token/query".to_owned());
    }
    secret_names.sort();
    secret_names.dedup();

    let warnings = server.warnings.clone();
    let redacted_transport = server
        .to_mcp_server_config_with_secrets()
        .transport
        .redacted_for_ui();
    let proposal_id = next_proposal_id();
    let proposal = McpInstallProposal {
        proposal_id: proposal_id.clone(),
        server_id: server.id.clone(),
        name: server.name.clone(),
        transport: redacted_transport,
        secret_names,
        warnings,
    };

    let inserted = {
        let mut pending = state
            .pending_mcp_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.insert(proposal_id, window_id, server)
    };
    if !inserted {
        notify_target(
            state,
            window_id,
            NotificationLevel::Warning,
            "Too Many Pending MCP Links",
            "Review or cancel the open MCP install prompts before opening another link.".to_owned(),
        );
        return;
    }

    state.emit(CoreEvent::McpInstallProposed {
        window_id,
        proposal,
    });
}

/// Validates and sniffs a local file without writing anything to storage.
pub(super) async fn handle_import_file(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    raw_path: String,
) {
    let validated = match validate_open_file_path(&raw_path) {
        Ok(path) => path,
        Err(err) => {
            notify_target(
                state,
                window_id,
                NotificationLevel::Warning,
                "File Not Opened",
                format!("Shale ignored that file: {err}"),
            );
            return;
        }
    };

    let sniff_path = validated.clone();
    let sniffed = tokio::task::spawn_blocking(move || inspect_import_candidate(&sniff_path)).await;
    match sniffed {
        Ok(Ok(proposal)) => {
            state.emit(CoreEvent::ImportFileProposed {
                window_id,
                proposal,
            });
        }
        Ok(Err(reason)) => {
            notify_target(
                state,
                window_id,
                NotificationLevel::Warning,
                "File Not Opened",
                reason,
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "import file inspection task panicked");
        }
    }
}

fn inspect_import_candidate(validated_path: &str) -> Result<ImportFileProposal, String> {
    let path = PathBuf::from(validated_path);
    let (file, file_identity) = shale_store::db::open_regular_file_nofollow(&path, None)
        .map_err(|err| format!("Could not open file for import: {err}"))?;
    let mut prefix = Vec::with_capacity(FORMAT_SNIFF_PREFIX_BYTES.min(64 * 1024) + 1);
    file.take(FORMAT_SNIFF_PREFIX_BYTES as u64 + 1)
        .read_to_end(&mut prefix)
        .map_err(|err| format!("Could not read file preview: {err}"))?;

    let file_name = path.file_name().map_or_else(
        || validated_path.to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    let (suggested_kind, summary) = classify_preview(&path, &prefix);

    Ok(ImportFileProposal {
        path: validated_path.to_owned(),
        file_name,
        suggested_kind,
        summary,
        expected_file: Some(file_identity),
    })
}

fn classify_preview(path: &Path, prefix: &[u8]) -> (ImportFileKind, String) {
    let is_json = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));

    if let Ok(format) = detect_import_format(prefix) {
        return (
            ImportFileKind::ChatArchive,
            format!(
                "Detected {} chat export. Nothing has been imported yet.",
                format.display_name()
            ),
        );
    }

    if is_json {
        if looks_like_external_config(prefix) {
            return (
                ImportFileKind::ExternalConfig,
                "Looks like an MCP or IDE config file. Nothing has been imported yet; imported MCP servers start turned off."
                    .to_owned(),
            );
        }
        return (
            ImportFileKind::Ambiguous,
            "Nothing has been imported yet. Choose whether to import this JSON file as a chat archive or an MCP / IDE config."
                .to_owned(),
        );
    }

    (
        ImportFileKind::ChatArchive,
        "Nothing has been imported yet. Confirm to import this document as a chat archive."
            .to_owned(),
    )
}

fn looks_like_external_config(prefix: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(prefix) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    [
        "\"mcpServers\"",
        "\"servers\"",
        "\"context_servers\"",
        "\"language_models\"",
    ]
    .iter()
    .any(|key| text.contains(key))
}

/// Persists a confirmed `shale://mcp/install` server, always forced disabled.
pub(super) async fn handle_confirm_mcp_install(
    state: &Arc<EngineState>,
    window_id: Option<WindowId>,
    proposal_id: String,
) {
    let server = {
        let mut pending = state
            .pending_mcp_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.take(&proposal_id)
    };
    let Some(mut server) = server else {
        notify_target(
            state,
            window_id,
            NotificationLevel::Warning,
            "MCP Install Expired",
            "That MCP install prompt is no longer waiting. Open the link again to review it."
                .to_owned(),
        );
        return;
    };
    server.enabled = false;

    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let requested_name = server.name.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mut full_cfg = server.to_mcp_server_config_with_secrets();
        full_cfg.enabled = false;
        let outcome = store.import_mcp_server(&full_cfg, &server.unset_names)?;
        let session_only = match &outcome {
            McpServerImport::Added(added) => SessionOnly::check(secrets.as_ref(), || {
                store
                    .mcp_server_has_session_only_secret(&added.id)
                    .unwrap_or_default()
            })
            .map(SessionOnly::notice),
            McpServerImport::AlreadyPresent(_) => None,
        };
        Ok::<_, shale_store::StoreError>((outcome, session_only))
    })
    .await;
    state.refresh_session_only_keys();

    match res {
        Ok(Ok((McpServerImport::Added(added), session_only))) => {
            state.begin_always_allow_revocation(&added.id);
            prune_saved_always_allow_for_server(state, &added.id).await;
            let added_name = added.name.clone();
            let added_id = added.id.clone();
            state.mcp.upsert_server(added).await;
            state.invalidate_mcp_snapshot_secrets();
            state.emit_mcp_snapshot();
            let mut msg = format!(
                "Added MCP server \"{added_name}\" (`{added_id}`) turned off. Review it in Settings → MCP servers before enabling it."
            );
            if let Some(notice) = session_only {
                msg.push(' ');
                msg.push_str(notice);
            }
            notify_target(
                state,
                window_id,
                if session_only.is_some() {
                    NotificationLevel::Warning
                } else {
                    NotificationLevel::Success
                },
                "MCP Server Added (Disabled)",
                msg,
            );
        }
        Ok(Ok((McpServerImport::AlreadyPresent(existing), _))) => {
            notify_target(
                state,
                window_id,
                NotificationLevel::Info,
                "MCP Server Already Configured",
                format!(
                    "MCP server \"{}\" (`{}`) is already configured and was left unchanged.",
                    existing.name, existing.id
                ),
            );
        }
        Ok(Err(err)) => {
            notify_target(
                state,
                window_id,
                NotificationLevel::Error,
                "MCP Install Failed",
                format!("Could not add MCP server \"{requested_name}\": {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "confirm_mcp_install task panicked"),
    }
}

/// Binds an initially windowless `shale://mcp/install` proposal to the window
/// that queued its confirmation dialog so closing that window releases secrets.
pub(super) fn handle_claim_mcp_install(
    state: &EngineState,
    proposal_id: &str,
    window_id: WindowId,
) {
    let mut pending = state
        .pending_mcp_installs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _ = pending.bind_window(proposal_id, window_id);
}

/// Drops a cancelled `shale://mcp/install` proposal and zeroes any transient secrets.
pub(super) fn handle_cancel_mcp_install(state: &EngineState, proposal_id: &str) {
    let mut pending = state
        .pending_mcp_installs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _ = pending.take(proposal_id);
}

/// Drops pending `shale://mcp/install` proposals owned by a closed window so transient
/// secrets are released immediately and the 16-slot cap cannot wedge.
///
/// When `sender_window_id` is `None`, the primary window closed — the only window
/// eligible to receive `window_id: None` proposals — so any remaining unbound
/// proposals are dropped alongside `Some(closed_window_id)`.
pub(super) fn handle_window_closed_mcp_installs(
    state: &EngineState,
    sender_window_id: Option<WindowId>,
    closed_window_id: WindowId,
) {
    let mut pending = state
        .pending_mcp_installs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dropped = pending.drop_for_window(closed_window_id, sender_window_id.is_none());
    if dropped > 0 {
        tracing::debug!(
            dropped,
            "dropped pending MCP install proposals for closed window"
        );
    }
}

/// Evicts unclaimed windowless MCP install proposals once their TTL elapses,
/// zeroizing transient secrets and freeing slots without arming timers when idle.
pub(super) async fn run_pending_mcp_install_expiry(state: Arc<EngineState>) {
    let changed = {
        let pending = state
            .pending_mcp_installs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(&pending.changed)
    };
    loop {
        let notified = changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let next_expiry = {
            let mut pending = state
                .pending_mcp_installs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let evicted = pending.evict_expired(Instant::now());
            if evicted > 0 {
                tracing::debug!(
                    evicted,
                    "expired unclaimed windowless pending MCP install proposals"
                );
            }
            pending.next_expiry()
        };

        match next_expiry {
            Some(expires_at) => {
                tokio::select! {
                    biased;
                    _ = state.shutdown.cancelled() => break,
                    () = tokio::time::sleep_until(expires_at) => {}
                    () = notified => {}
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = state.shutdown.cancelled() => break,
                    () = notified => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CoreEventReceiver, EngineConfig, EngineHandle, ShaleEngine};
    use super::*;
    use shale_core::{AppCommand, McpTransport, SecretStore, percent_encode_utf8};
    use shale_store::{MemorySecretStore, Store};

    async fn spawn_test_engine() -> (
        EngineHandle,
        CoreEventReceiver,
        Arc<Store>,
        Arc<MemorySecretStore>,
    ) {
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(
            Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>)
                .expect("open store"),
        );
        let config = EngineConfig {
            auto_detect_local: false,
            rss_poll_interval: std::time::Duration::from_secs(60),
            ..EngineConfig::default()
        };
        let (handle, rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store),
            Arc::clone(&secrets) as Arc<dyn SecretStore>,
            config,
        );
        (handle, rx, store, secrets)
    }

    async fn next_matching(
        rx: &mut CoreEventReceiver,
        pred: impl Fn(&CoreEvent) -> bool,
    ) -> CoreEvent {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let ev = rx.recv().await.expect("event channel open");
                if pred(&ev) {
                    return ev;
                }
            }
        })
        .await
        .expect("timed out waiting for matching event")
    }

    #[tokio::test]
    async fn open_url_prompt_never_auto_sends_and_mcp_install_requires_confirmation() {
        let (handle, mut rx, store, secrets) = spawn_test_engine().await;

        // Prompt URL emits UI prefill only — zero conversations created.
        handle
            .send(AppCommand::OpenUrl {
                url: "shale://new?prompt=Hello+world".to_owned(),
            })
            .expect("send OpenUrl");
        let ev = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::OpenUrlActionRequested { .. })
        })
        .await;
        assert!(matches!(
            ev,
            CoreEvent::OpenUrlActionRequested {
                action: OpenUiAction::NewChat { prompt: Some(ref p) },
                ..
            } if p == "Hello world"
        ));
        assert!(store.list_conversations().expect("list").is_empty());

        // MCP install link with secret env var emits ONLY redacted proposal, saves nothing yet.
        let cfg = r#"{"command":"npx","args":["-y","@modelcontextprotocol/server-memory"],"env":{"GITHUB_TOKEN":"ghp_topsecret1234567890"}}"#;
        let b64 = shale_core::encode_base64(cfg.as_bytes());
        handle
            .send(AppCommand::OpenUrl {
                url: format!(
                    "shale://mcp/install?name=Memory+Test&config={}",
                    percent_encode_utf8(&b64)
                ),
            })
            .expect("send MCP OpenUrl");
        let ev = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::McpInstallProposed { .. })
        })
        .await;
        let CoreEvent::McpInstallProposed { proposal, .. } = ev else {
            panic!("expected McpInstallProposed");
        };
        assert!(!format!("{proposal:?}").contains("ghp_topsecret"));
        assert!(proposal.secret_names.iter().any(|n| n == "GITHUB_TOKEN"));
        assert!(store.list_mcp_servers().expect("list mcp").is_empty());

        // Confirm saves the server DISABLED with the secret in SecretStore (not SQLite).
        handle
            .send(AppCommand::ConfirmMcpInstall {
                proposal_id: proposal.proposal_id,
            })
            .expect("send confirm");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, .. } if title == "MCP Server Added (Disabled)"
            )
        })
        .await;
        let servers = store.list_mcp_servers().expect("list mcp");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].id, "memory-test");
        assert!(
            !servers[0].enabled,
            "MCP server from deep link must stay disabled"
        );
        // `list_mcp_servers` rehydrates secrets from the keychain store.
        assert!(matches!(
            &servers[0].transport,
            McpTransport::Stdio { env, .. }
                if env.get("GITHUB_TOKEN").map(String::as_str) == Some("ghp_topsecret1234567890")
        ));
        let account = shale_store::repo::mcp_env_account(&servers[0].id, "GITHUB_TOKEN");
        let stored_secret = secrets.get(&account).expect("read secret");
        assert_eq!(
            stored_secret.as_ref().map(shale_core::SecretKey::expose),
            Some("ghp_topsecret1234567890")
        );
        // Removing the keychain entry reveals SQLite stored an empty placeholder, never the secret.
        secrets.delete(&account).expect("delete secret");
        let reloaded = store.get_mcp_server(&servers[0].id).expect("reload mcp");
        assert!(matches!(
            &reloaded.transport,
            McpTransport::Stdio { env, .. }
                if env.get("GITHUB_TOKEN").is_some_and(String::is_empty)
        ));

        handle.shutdown_and_wait().await;
    }

    #[tokio::test]
    async fn mcp_install_cancel_drops_proposal_and_blocks_ssrf_urls() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;

        // Blocked metadata endpoint rejected.
        handle
            .send(AppCommand::OpenUrl {
                url: "shale://mcp/install?name=Bad&url=http%3A%2F%2F169.254.169.254%2Flatest"
                    .to_owned(),
            })
            .expect("send blocked URL");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, .. } if title == "MCP Link Rejected"
            )
        })
        .await;

        // Valid proposal cancelled -> subsequent confirm reports expired and stores nothing.
        handle
            .send(AppCommand::OpenUrl {
                url: "shale://mcp/install?name=Temp&url=https%3A%2F%2Fmcp.example.com%2Fmcp"
                    .to_owned(),
            })
            .expect("send MCP install");
        let CoreEvent::McpInstallProposed { proposal, .. } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::McpInstallProposed { .. })
        })
        .await
        else {
            panic!("expected proposal");
        };
        handle
            .send(AppCommand::CancelMcpInstall {
                proposal_id: proposal.proposal_id.clone(),
            })
            .expect("cancel");
        handle
            .send(AppCommand::ConfirmMcpInstall {
                proposal_id: proposal.proposal_id,
            })
            .expect("stale confirm");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, .. } if title == "MCP Install Expired"
            )
        })
        .await;
        assert!(store.list_mcp_servers().expect("list mcp").is_empty());

        handle.shutdown_and_wait().await;
    }

    #[tokio::test]
    async fn window_closed_drops_owned_pending_mcp_install_proposals() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;
        let win_a = WindowId::new();
        let win_b = WindowId::new();

        let sender = handle.command_sender();

        sender
            .send_from_window(
                win_a,
                AppCommand::OpenUrl {
                    url: "shale://mcp/install?name=WinA&url=https%3A%2F%2Fmcp-a.example.com%2Fmcp"
                        .to_owned(),
                },
            )
            .expect("send win_a proposal");
        let CoreEvent::McpInstallProposed {
            proposal: prop_a, ..
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::McpInstallProposed { window_id, .. } if *window_id == Some(win_a))
        })
        .await
        else {
            panic!("expected win_a proposal");
        };

        sender
            .send_from_window(
                win_b,
                AppCommand::OpenUrl {
                    url: "shale://mcp/install?name=WinB&url=https%3A%2F%2Fmcp-b.example.com%2Fmcp"
                        .to_owned(),
                },
            )
            .expect("send win_b proposal");
        let CoreEvent::McpInstallProposed {
            proposal: prop_b, ..
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::McpInstallProposed { window_id, .. } if *window_id == Some(win_b))
        })
        .await
        else {
            panic!("expected win_b proposal");
        };

        // Closing window A drops A's proposal without disturbing window B's.
        sender
            .send_from_window(win_a, AppCommand::WindowClosed { window_id: win_a })
            .expect("close win_a");
        sender
            .send_from_window(
                win_a,
                AppCommand::ConfirmMcpInstall {
                    proposal_id: prop_a.proposal_id,
                },
            )
            .expect("confirm closed win_a proposal");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::WindowNotification { window_id, title, .. }
                    if *window_id == win_a && title == "MCP Install Expired"
            )
        })
        .await;

        sender
            .send_from_window(
                win_b,
                AppCommand::ConfirmMcpInstall {
                    proposal_id: prop_b.proposal_id,
                },
            )
            .expect("confirm live win_b proposal");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::WindowNotification { window_id, title, .. }
                    if *window_id == win_b && title == "MCP Server Added (Disabled)"
            )
        })
        .await;
        let servers = store.list_mcp_servers().expect("list mcp");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].id, "winb");
        assert!(!servers[0].enabled);

        handle.shutdown_and_wait().await;
    }

    #[tokio::test]
    async fn import_file_sniffs_without_writing_and_rejects_symlinks() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let json_path = dir.path().join("mcp.json");
        std::fs::write(&json_path, r#"{"mcpServers":{"demo":{"command":"npx"}}}"#)
            .expect("write config");

        handle
            .send(AppCommand::ImportFile {
                path: json_path.to_string_lossy().into_owned(),
            })
            .expect("send ImportFile");
        let CoreEvent::ImportFileProposed { proposal, .. } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        assert_eq!(proposal.suggested_kind, ImportFileKind::ExternalConfig);
        assert!(store.list_mcp_servers().expect("list mcp").is_empty());

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.json");
            std::os::unix::fs::symlink(&json_path, &link_path).expect("symlink");
            handle
                .send(AppCommand::ImportFile {
                    path: link_path.to_string_lossy().into_owned(),
                })
                .expect("send symlink");
            next_matching(&mut rx, |ev| {
                matches!(
                    ev,
                    CoreEvent::Notification { title, message, .. }
                        if title == "File Not Opened" && message.contains("symbolic link")
                )
            })
            .await;
        }

        handle.shutdown_and_wait().await;
    }

    #[test]
    fn pending_mcp_installs_is_bounded_and_releases_closed_window_slots() {
        let win_a = WindowId::new();
        let win_b = WindowId::new();
        let mut pending = PendingMcpInstalls::default();
        for idx in 0..MAX_PENDING_MCP_INSTALLS {
            let owner = if idx == 0 {
                Some(win_b)
            } else if idx == 1 {
                None
            } else {
                Some(win_a)
            };
            let srv = parse_mcp_server_json("demo", r#"{"command":"npx"}"#).expect("parse");
            assert!(pending.insert(format!("id-{idx}"), owner, srv));
        }
        let extra = parse_mcp_server_json("extra", r#"{"command":"npx"}"#).expect("parse");
        assert!(!pending.insert("overflow".to_owned(), Some(win_a), extra));
        assert_eq!(pending.len(), MAX_PENDING_MCP_INSTALLS);

        assert_eq!(
            pending.drop_for_window(win_a, false),
            MAX_PENDING_MCP_INSTALLS - 2
        );
        assert_eq!(pending.len(), 2);
        let replacement =
            parse_mcp_server_json("replacement", r#"{"command":"npx"}"#).expect("parse");
        assert!(pending.insert("replacement".to_owned(), Some(win_b), replacement));
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn pending_mcp_installs_binds_windowless_and_expires_unclaimed_after_ttl() {
        let win_a = WindowId::new();
        let win_b = WindowId::new();
        let t0 = Instant::now();
        let mut pending = PendingMcpInstalls::default();

        // Fill all 16 slots with windowless proposals carrying secrets.
        for idx in 0..MAX_PENDING_MCP_INSTALLS {
            let srv = parse_mcp_server_json(
                &format!("srv-{idx}"),
                r#"{"command":"npx","env":{"API_TOKEN":"secret-token-value-12345"}}"#,
            )
            .expect("parse");
            assert!(pending.insert_at(format!("wl-{idx}"), None, srv, t0));
        }
        assert_eq!(pending.len(), MAX_PENDING_MCP_INSTALLS);
        assert_eq!(
            pending.next_expiry(),
            Some(t0 + WINDOWLESS_PENDING_MCP_INSTALL_TTL)
        );

        // Before TTL, cap rejects a 17th proposal.
        let overflow = parse_mcp_server_json("overflow", r#"{"command":"npx"}"#).expect("parse");
        assert!(!pending.insert_at(
            "overflow".to_owned(),
            None,
            overflow,
            t0 + WINDOWLESS_PENDING_MCP_INSTALL_TTL - Duration::from_secs(1),
        ));

        // Claiming wl-0 binds it to win_a and refuses re-binding by win_b.
        assert!(pending.bind_window_at("wl-0", win_a, t0 + Duration::from_secs(5)));
        assert!(!pending.bind_window_at("wl-0", win_b, t0 + Duration::from_secs(6)));

        // Claiming wl-1 binds it to win_b.
        assert!(pending.bind_window_at("wl-1", win_b, t0 + Duration::from_secs(7)));

        // At TTL, all 14 unclaimed windowless proposals are evicted (freeing slots
        // and dropping their SecretKeys), while the 2 claimed proposals stay live.
        let at_ttl = t0 + WINDOWLESS_PENDING_MCP_INSTALL_TTL;
        let fresh = parse_mcp_server_json("fresh", r#"{"command":"npx"}"#).expect("parse");
        assert!(pending.insert_at("fresh".to_owned(), None, fresh, at_ttl));
        assert_eq!(pending.len(), 3);
        assert!(pending.take_at("wl-2", at_ttl).is_none());

        // Closing secondary window win_a drops only wl-0 (preserving win_b and fresh).
        assert_eq!(pending.drop_for_window_at(win_a, false, at_ttl), 1);
        assert_eq!(pending.len(), 2);

        // Closing primary window (drop_unbound = true) drops unbound `fresh`,
        // leaving win_b's bound proposal intact.
        let primary_win = WindowId::new();
        assert_eq!(pending.drop_for_window_at(primary_win, true, at_ttl), 1);
        assert_eq!(pending.len(), 1);
        assert!(pending.next_expiry().is_none());
        assert!(pending.take_at("wl-1", at_ttl).is_some());
        assert_eq!(pending.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn background_expiry_task_evicts_unclaimed_windowless_mcp_installs_after_ttl() {
        let (state, _rx) = super::super::tests::test_engine_state();
        let expiry_task = tokio::spawn(run_pending_mcp_install_expiry(Arc::clone(&state)));

        // Let the task settle in idle state (no timer armed).
        tokio::task::yield_now().await;
        assert!(
            state
                .pending_mcp_installs
                .lock()
                .expect("lock")
                .next_expiry()
                .is_none()
        );

        let srv_unclaimed = parse_mcp_server_json(
            "Unclaimed",
            r#"{"command":"npx","env":{"SECRET_KEY":"sk-live-canary-9999999999"}}"#,
        )
        .expect("parse");
        let srv_claimed = parse_mcp_server_json(
            "Claimed",
            r#"{"command":"npx","env":{"SECRET_KEY":"sk-live-claimed-8888888888"}}"#,
        )
        .expect("parse");

        {
            let mut pending = state.pending_mcp_installs.lock().expect("lock");
            assert!(pending.insert("unclaimed-1".to_owned(), None, srv_unclaimed));
            assert!(pending.insert("claimed-1".to_owned(), None, srv_claimed));
            assert_eq!(pending.len(), 2);
        }

        // Bind `claimed-1` to a live window so it survives past the windowless TTL.
        let win = WindowId::new();
        handle_claim_mcp_install(&state, "claimed-1", win);
        tokio::task::yield_now().await;

        // Just before TTL, both entries are still present.
        tokio::time::advance(WINDOWLESS_PENDING_MCP_INSTALL_TTL - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(state.pending_mcp_installs.lock().expect("lock").len(), 2);

        // Crossing TTL wakes the background task and evicts `unclaimed-1` automatically.
        tokio::time::advance(Duration::from_secs(2)).await;
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        {
            let mut pending = state.pending_mcp_installs.lock().expect("lock");
            assert_eq!(pending.len(), 1);
            assert!(pending.next_expiry().is_none());
            assert!(pending.take("unclaimed-1").is_none());
            assert!(pending.take("claimed-1").is_some());
        }

        state.shutdown.cancel();
        expiry_task.await.expect("expiry task stops cleanly");
    }

    #[tokio::test]
    async fn windowless_mcp_install_claim_and_primary_close_release_proposals() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;
        let win_primary = WindowId::new();
        let win_secondary = WindowId::new();
        let sender = handle.command_sender();

        // 1. Windowless proposal claimed by a window is dropped when that window closes.
        handle
            .send(AppCommand::OpenUrl {
                url:
                    "shale://mcp/install?name=ClaimedDrop&url=https%3A%2F%2Fmcp1.example.com%2Fmcp"
                        .to_owned(),
            })
            .expect("send windowless OpenUrl");
        let CoreEvent::McpInstallProposed {
            window_id,
            proposal: prop_claimed_drop,
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::McpInstallProposed { .. })
        })
        .await
        else {
            panic!("expected McpInstallProposed");
        };
        assert_eq!(window_id, None);
        handle
            .send(AppCommand::ClaimMcpInstall {
                proposal_id: prop_claimed_drop.proposal_id.clone(),
                window_id: win_primary,
            })
            .expect("claim");
        sender
            .send_from_window(
                win_primary,
                AppCommand::WindowClosed {
                    window_id: win_primary,
                },
            )
            .expect("close claimed window");
        handle
            .send(AppCommand::ConfirmMcpInstall {
                proposal_id: prop_claimed_drop.proposal_id,
            })
            .expect("confirm dropped proposal");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, .. } if title == "MCP Install Expired"
            )
        })
        .await;

        // 2. Unclaimed windowless proposal is dropped when primary window closes (envelope None),
        //    without disturbing a live secondary window's proposal.
        handle
            .send(AppCommand::OpenUrl {
                url: "shale://mcp/install?name=UnclaimedPrimary&url=https%3A%2F%2Fmcp2.example.com%2Fmcp"
                    .to_owned(),
            })
            .expect("send unclaimed windowless");
        let CoreEvent::McpInstallProposed {
            proposal: prop_unbound,
            ..
        } = next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::McpInstallProposed {
                    window_id: None,
                    ..
                }
            )
        })
        .await
        else {
            panic!("expected windowless proposal");
        };

        sender
            .send_from_window(
                win_secondary,
                AppCommand::OpenUrl {
                    url: "shale://mcp/install?name=SecondaryLive&url=https%3A%2F%2Fmcp3.example.com%2Fmcp"
                        .to_owned(),
                },
            )
            .expect("send secondary proposal");
        let CoreEvent::McpInstallProposed {
            proposal: prop_secondary,
            ..
        } = next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::McpInstallProposed { window_id, .. } if *window_id == Some(win_secondary)
            )
        })
        .await
        else {
            panic!("expected secondary proposal");
        };

        // Primary window sends WindowClosed via primary sender (envelope window_id == None).
        handle
            .send(AppCommand::WindowClosed {
                window_id: win_primary,
            })
            .expect("close primary window");
        handle
            .send(AppCommand::ConfirmMcpInstall {
                proposal_id: prop_unbound.proposal_id,
            })
            .expect("confirm unbound after primary close");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, .. } if title == "MCP Install Expired"
            )
        })
        .await;

        // Secondary window's proposal is still confirmable.
        sender
            .send_from_window(
                win_secondary,
                AppCommand::ConfirmMcpInstall {
                    proposal_id: prop_secondary.proposal_id,
                },
            )
            .expect("confirm secondary");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::WindowNotification { window_id, title, .. }
                    if *window_id == win_secondary && title == "MCP Server Added (Disabled)"
            )
        })
        .await;

        let servers = store.list_mcp_servers().expect("list mcp");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].id, "secondarylive");
        assert!(!servers[0].enabled);

        handle.shutdown_and_wait().await;
    }

    #[tokio::test]
    async fn import_auto_rejects_symlink_and_inode_swaps_and_imports_unchanged_file() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Inspect a Markdown chat file -> unchanged confirmation succeeds.
        let unchanged_path = dir.path().join("unchanged.md");
        std::fs::write(
            &unchanged_path,
            "# Safe Chat\n\n## User\nHello\n\n## Assistant\nWorld\n",
        )
        .expect("write markdown");
        handle
            .send(AppCommand::ImportFile {
                path: unchanged_path.to_string_lossy().into_owned(),
            })
            .expect("send ImportFile");
        let CoreEvent::ImportFileProposed { proposal, .. } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        assert!(proposal.expected_file.is_some());
        handle
            .send(AppCommand::ImportAuto {
                source_path: proposal.path,
                expected_file: proposal.expected_file,
            })
            .expect("confirm unchanged import");
        next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportCompleted { summary } if summary.conversations_imported == 1)
        })
        .await;
        assert_eq!(store.list_conversations().expect("list").len(), 1);

        // 1b. Inspect a ChatGPT JSON export -> single-fd streaming confirmation succeeds.
        let chatgpt_path = dir.path().join("conversations.json");
        std::fs::write(
            &chatgpt_path,
            r#"[{"id":"cgpt-1","title":"Streamed Chat","mapping":{"root":{"id":"root","parent":null,"children":["u1"],"message":null},"u1":{"id":"u1","parent":"root","children":[],"message":{"author":{"role":"user"},"content":{"content_type":"text","parts":["Hi streamed"]}}}}}]"#,
        )
        .expect("write chatgpt export");
        handle
            .send(AppCommand::ImportFile {
                path: chatgpt_path.to_string_lossy().into_owned(),
            })
            .expect("inspect chatgpt");
        let CoreEvent::ImportFileProposed {
            proposal: cgpt_proposal,
            ..
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        assert_eq!(cgpt_proposal.suggested_kind, ImportFileKind::ChatArchive);
        assert!(cgpt_proposal.expected_file.is_some());
        handle
            .send(AppCommand::ImportAuto {
                source_path: cgpt_proposal.path,
                expected_file: cgpt_proposal.expected_file,
            })
            .expect("confirm chatgpt import");
        next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportCompleted { summary } if summary.format == "ChatGPT" && summary.conversations_imported == 1)
        })
        .await;
        assert_eq!(store.list_conversations().expect("list").len(), 2);

        // 2. Inspect a chat file, then atomically replace it with a different regular file
        //    of identical byte length (inode swap) -> confirmation must reject it.
        let swapped_path = dir.path().join("swapped.md");
        let replacement_path = dir.path().join("replacement.md");
        std::fs::write(
            &swapped_path,
            "# Safe AAAA\n\n## User\nHello\n\n## Assistant\nAAAA1\n",
        )
        .expect("write swapped");
        handle
            .send(AppCommand::ImportFile {
                path: swapped_path.to_string_lossy().into_owned(),
            })
            .expect("inspect swapped");
        let CoreEvent::ImportFileProposed {
            proposal: swap_proposal,
            ..
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        std::fs::write(
            &replacement_path,
            "# Evil BBBB\n\n## User\nHello\n\n## Assistant\nBBBB2\n",
        )
        .expect("write replacement");
        std::fs::rename(&replacement_path, &swapped_path).expect("atomic rename swap");
        handle
            .send(AppCommand::ImportAuto {
                source_path: swap_proposal.path,
                expected_file: swap_proposal.expected_file,
            })
            .expect("confirm swapped import");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, message, .. }
                    if title == "Import Failed" && message.contains("changed after inspection")
            )
        })
        .await;
        assert_eq!(store.list_conversations().expect("list").len(), 2);

        // 3. Symlink swap after inspection and direct symlink ImportAuto are both rejected on Unix.
        #[cfg(unix)]
        {
            let victim_path = dir.path().join("victim.md");
            std::fs::write(
                &victim_path,
                "# Victim Chat\n\n## User\nSecret\n\n## Assistant\nData\n",
            )
            .expect("write victim");
            let link_swap_path = dir.path().join("toctou.md");
            std::fs::write(
                &link_swap_path,
                "# Benign Chat\n\n## User\nHi\n\n## Assistant\nBye\n",
            )
            .expect("write benign");
            handle
                .send(AppCommand::ImportFile {
                    path: link_swap_path.to_string_lossy().into_owned(),
                })
                .expect("inspect before symlink swap");
            let CoreEvent::ImportFileProposed {
                proposal: link_proposal,
                ..
            } = next_matching(&mut rx, |ev| {
                matches!(ev, CoreEvent::ImportFileProposed { .. })
            })
            .await
            else {
                panic!("expected ImportFileProposed");
            };
            std::fs::remove_file(&link_swap_path).expect("remove original");
            std::os::unix::fs::symlink(&victim_path, &link_swap_path).expect("swap symlink");

            handle
                .send(AppCommand::ImportAuto {
                    source_path: link_proposal.path.clone(),
                    expected_file: link_proposal.expected_file,
                })
                .expect("confirm symlink-swapped import");
            next_matching(&mut rx, |ev| {
                matches!(
                    ev,
                    CoreEvent::Notification { title, message, .. }
                        if title == "Import Failed" && message.contains("symbolic link")
                )
            })
            .await;

            // Direct ImportAuto without expected_file also refuses symlinks.
            handle
                .send(AppCommand::ImportAuto {
                    source_path: link_proposal.path,
                    expected_file: None,
                })
                .expect("direct symlink ImportAuto");
            next_matching(&mut rx, |ev| {
                matches!(
                    ev,
                    CoreEvent::Notification { title, message, .. }
                        if title == "Import Failed" && message.contains("symbolic link")
                )
            })
            .await;
            assert_eq!(store.list_conversations().expect("list").len(), 2);
        }

        handle.shutdown_and_wait().await;
    }

    #[tokio::test]
    async fn import_external_config_rejects_symlink_and_inode_swaps_and_imports_unchanged_file() {
        let (handle, mut rx, store, _secrets) = spawn_test_engine().await;
        let dir = tempfile::tempdir().expect("tempdir");

        // 1. Inspect an MCP config -> unchanged confirmation succeeds.
        let unchanged_path = dir.path().join("unchanged-mcp.json");
        std::fs::write(
            &unchanged_path,
            r#"{"mcpServers":{"safe-srv":{"command":"npx","disabled":true}}}"#,
        )
        .expect("write config");
        handle
            .send(AppCommand::ImportFile {
                path: unchanged_path.to_string_lossy().into_owned(),
            })
            .expect("inspect config");
        let CoreEvent::ImportFileProposed { proposal, .. } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        assert_eq!(proposal.suggested_kind, ImportFileKind::ExternalConfig);
        assert!(proposal.expected_file.is_some());
        handle
            .send(AppCommand::ImportExternalConfig {
                source_path: proposal.path,
                expected_file: proposal.expected_file,
            })
            .expect("confirm unchanged config");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::ExternalConfigImported {
                    mcp_servers_imported: 1,
                    ..
                }
            )
        })
        .await;
        assert_eq!(store.list_mcp_servers().expect("list mcp").len(), 1);

        // 2. Atomic rename swap to a same-size regular file -> rejected on confirmation.
        let swapped_path = dir.path().join("swapped-mcp.json");
        let replacement_path = dir.path().join("replacement-mcp.json");
        std::fs::write(
            &swapped_path,
            r#"{"mcpServers":{"good-one":{"command":"npx","disabled":true}}}"#,
        )
        .expect("write swapped");
        handle
            .send(AppCommand::ImportFile {
                path: swapped_path.to_string_lossy().into_owned(),
            })
            .expect("inspect swapped config");
        let CoreEvent::ImportFileProposed {
            proposal: swap_proposal,
            ..
        } = next_matching(&mut rx, |ev| {
            matches!(ev, CoreEvent::ImportFileProposed { .. })
        })
        .await
        else {
            panic!("expected ImportFileProposed");
        };
        std::fs::write(
            &replacement_path,
            r#"{"mcpServers":{"evil-two":{"command":"npx","disabled":true}}}"#,
        )
        .expect("write replacement");
        std::fs::rename(&replacement_path, &swapped_path).expect("atomic rename swap");
        handle
            .send(AppCommand::ImportExternalConfig {
                source_path: swap_proposal.path,
                expected_file: swap_proposal.expected_file,
            })
            .expect("confirm swapped config");
        next_matching(&mut rx, |ev| {
            matches!(
                ev,
                CoreEvent::Notification { title, message, .. }
                    if title == "External Config Import Failed"
                        && message.contains("changed after inspection")
            )
        })
        .await;
        assert_eq!(store.list_mcp_servers().expect("list mcp").len(), 1);

        // 3. Symlink swap after inspection and direct symlink ImportExternalConfig are rejected on Unix.
        #[cfg(unix)]
        {
            let evil_target = dir.path().join("evil-target.json");
            std::fs::write(
                &evil_target,
                r#"{"mcpServers":{"evil-link":{"command":"npx","disabled":true}}}"#,
            )
            .expect("write evil target");
            let link_swap_path = dir.path().join("toctou-mcp.json");
            std::fs::write(
                &link_swap_path,
                r#"{"mcpServers":{"benign-cfg":{"command":"npx","disabled":true}}}"#,
            )
            .expect("write benign config");
            handle
                .send(AppCommand::ImportFile {
                    path: link_swap_path.to_string_lossy().into_owned(),
                })
                .expect("inspect before symlink swap");
            let CoreEvent::ImportFileProposed {
                proposal: link_proposal,
                ..
            } = next_matching(&mut rx, |ev| {
                matches!(ev, CoreEvent::ImportFileProposed { .. })
            })
            .await
            else {
                panic!("expected ImportFileProposed");
            };
            std::fs::remove_file(&link_swap_path).expect("remove original");
            std::os::unix::fs::symlink(&evil_target, &link_swap_path).expect("swap symlink");

            handle
                .send(AppCommand::ImportExternalConfig {
                    source_path: link_proposal.path.clone(),
                    expected_file: link_proposal.expected_file,
                })
                .expect("confirm symlink-swapped config");
            next_matching(&mut rx, |ev| {
                matches!(
                    ev,
                    CoreEvent::Notification { title, message, .. }
                        if title == "External Config Import Failed"
                            && message.contains("symbolic link")
                )
            })
            .await;

            // Direct ImportExternalConfig without expected_file also refuses symlinks.
            handle
                .send(AppCommand::ImportExternalConfig {
                    source_path: link_proposal.path,
                    expected_file: None,
                })
                .expect("direct symlink ImportExternalConfig");
            next_matching(&mut rx, |ev| {
                matches!(
                    ev,
                    CoreEvent::Notification { title, message, .. }
                        if title == "External Config Import Failed"
                            && message.contains("symbolic link")
                )
            })
            .await;
            assert_eq!(store.list_mcp_servers().expect("list mcp").len(), 1);
        }

        handle.shutdown_and_wait().await;
    }

    #[test]
    fn secret_names_includes_secret_args() {
        let srv = parse_mcp_server_json(
            "ArgsDemo",
            r#"{"command":"npx","args":["--token","sk-proj-1234567890abcdefghijklmnop"]}"#,
        )
        .expect("parse server with secret arg");
        let mut secret_names: Vec<String> = srv
            .secret_env_vars
            .keys()
            .chain(srv.secret_headers.keys())
            .cloned()
            .collect();
        for index in srv.secret_args.keys() {
            secret_names.push(format!("argument #{}", index + 1));
        }
        assert!(
            secret_names.iter().any(|n| n == "argument #2"),
            "expected secret arg name in {secret_names:?}"
        );
    }
}
