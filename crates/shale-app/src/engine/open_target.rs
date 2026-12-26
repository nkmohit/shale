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

use shale_core::{
    CoreEvent, ImportFileKind, ImportFileProposal, McpInstallProposal, NotificationLevel,
    OpenTarget, OpenUiAction, ShaleUrlAction, WindowId, parse_open_url, validate_open_file_path,
};
use shale_providers::{ImportedMcpServer, parse_mcp_server_json};
use shale_store::repo::McpServerImport;
use shale_store::{FORMAT_SNIFF_PREFIX_BYTES, detect_import_format};

use super::EngineState;
use super::mcp::prune_saved_always_allow_for_server;
use super::secret_upgrade::SessionOnly;

/// Maximum unconfirmed `shale://mcp/install` proposals retained in engine memory.
pub(super) const MAX_PENDING_MCP_INSTALLS: usize = 16;

static NEXT_MCP_INSTALL_PROPOSAL_ID: AtomicU64 = AtomicU64::new(1);

fn next_proposal_id() -> String {
    format!(
        "mcp-install-{}",
        NEXT_MCP_INSTALL_PROPOSAL_ID.fetch_add(1, Ordering::Relaxed)
    )
}

struct PendingMcpInstall {
    window_id: Option<WindowId>,
    server: ImportedMcpServer,
}

/// Bounded store of pending MCP install proposals holding transient secret values.
#[derive(Default)]
pub(super) struct PendingMcpInstalls {
    entries: HashMap<String, PendingMcpInstall>,
}

impl PendingMcpInstalls {
    fn insert(
        &mut self,
        id: String,
        window_id: Option<WindowId>,
        server: ImportedMcpServer,
    ) -> bool {
        if self.entries.len() >= MAX_PENDING_MCP_INSTALLS {
            return false;
        }
        self.entries
            .insert(id, PendingMcpInstall { window_id, server });
        true
    }

    fn take(&mut self, id: &str) -> Option<ImportedMcpServer> {
        self.entries.remove(id).map(|entry| entry.server)
    }

    fn drop_for_window(&mut self, window_id: WindowId) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| entry.window_id != Some(window_id));
        before - self.entries.len()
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

fn open_regular_file_for_inspection(path: &Path) -> Result<std::fs::File, String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|err| format!("Could not inspect file: {err}"))?;
    if meta.file_type().is_symlink() {
        return Err("Refusing to open a symbolic link for import.".to_owned());
    }
    if !meta.file_type().is_file() {
        return Err("Only regular files can be opened for import.".to_owned());
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(shale_store::db::o_nofollow_flag());
    }
    let file = opts
        .open(path)
        .map_err(|err| format!("Could not open file: {err}"))?;
    let file_meta = file
        .metadata()
        .map_err(|err| format!("Could not inspect opened file: {err}"))?;
    if !file_meta.file_type().is_file() {
        return Err("Only regular files can be opened for import.".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if meta.dev() != file_meta.dev() || meta.ino() != file_meta.ino() {
            return Err("File changed while opening for import.".to_owned());
        }
    }
    Ok(file)
}

fn inspect_import_candidate(validated_path: &str) -> Result<ImportFileProposal, String> {
    let path = PathBuf::from(validated_path);
    let file = open_regular_file_for_inspection(&path)?;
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
pub(super) fn handle_window_closed_mcp_installs(state: &EngineState, window_id: WindowId) {
    let mut pending = state
        .pending_mcp_installs
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let dropped = pending.drop_for_window(window_id);
    if dropped > 0 {
        tracing::debug!(
            dropped,
            "dropped pending MCP install proposals for closed window"
        );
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

        assert_eq!(pending.drop_for_window(win_a), MAX_PENDING_MCP_INSTALLS - 2);
        assert_eq!(pending.len(), 2);
        let replacement =
            parse_mcp_server_json("replacement", r#"{"command":"npx"}"#).expect("parse");
        assert!(pending.insert("replacement".to_owned(), Some(win_b), replacement));
        assert_eq!(pending.len(), 3);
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
