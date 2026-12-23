use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{
    ConversationId, CoreEvent, ExportFormat, ImportSummary, McpTransport, NotificationLevel,
};
use shale_providers::{
    MAX_CONFIG_IMPORT_BYTES, detect_and_import_external_config, endpoint_keychain_account,
    is_same_endpoint,
};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
use shale_store::{
    ImportOptions, export_conversation_json, export_conversation_markdown,
    write_private_file_atomic,
};

use super::scheduler::BackgroundTaskCancel;
use super::*;

pub(super) async fn handle_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let res = tokio::task::spawn_blocking(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        let resolved = resolve_export_path(
            &destination_path,
            &tree.conversation().title,
            format,
            export_dir_override.as_deref(),
        )?;
        let payload = match format {
            ExportFormat::Markdown => export_conversation_markdown(&tree),
            ExportFormat::Json => export_conversation_json(&tree)?,
        };
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        write_private_file_atomic(&resolved, payload.as_bytes())?;
        Ok::<_, shale_store::StoreError>(Some(resolved))
    })
    .await;

    bridge.abort();

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(Some(resolved))) => {
            state.notify(
                NotificationLevel::Success,
                "Export Complete",
                format!("Exported conversation to {}", resolved.display()),
            );
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Export Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "export task panicked"),
    }
}

pub(super) fn default_export_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    dirs::download_dir()
        .or_else(dirs::document_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

pub(super) fn sanitize_export_filename(title: &str, format: ExportFormat) -> String {
    let ext = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Json => "json",
    };
    let mut slug = String::with_capacity(64);
    let mut last_dash = false;
    for ch in title.trim().chars() {
        if slug.len() >= 60 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !slug.is_empty() && !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    let stem = if trimmed.is_empty() {
        "conversation"
    } else {
        trimmed
    };
    format!("{stem}.{ext}")
}

pub(super) fn resolve_export_path(
    raw_destination: &str,
    conversation_title: &str,
    format: ExportFormat,
    override_dir: Option<&Path>,
) -> shale_store::StoreResult<PathBuf> {
    if raw_destination.contains('\0') {
        return Err(shale_store::StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "export path must not contain NUL bytes",
        )));
    }
    let trimmed = raw_destination.trim();
    if trimmed.is_empty() {
        let dir = default_export_dir(override_dir);
        return Ok(dir.join(sanitize_export_filename(conversation_title, format)));
    }

    let raw = PathBuf::from(trimmed);
    if raw.is_absolute() {
        return Ok(raw);
    }

    // Resolve relative paths into a guaranteed-writable user directory (never a
    // potentially read-only packaged bundle CWD like `/`), rejecting `..` traversal.
    let mut safe_rel = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => safe_rel.push(part),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(shale_store::StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "relative export path must not contain parent directory traversal (`..`)",
                )));
            }
        }
    }

    let base = default_export_dir(override_dir);
    if safe_rel.as_os_str().is_empty() {
        Ok(base.join(sanitize_export_filename(conversation_title, format)))
    } else {
        Ok(base.join(safe_rel))
    }
}

pub(super) async fn handle_import_chatgpt(
    state: &Arc<EngineState>,
    source_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let progress_state = Arc::clone(state);
    let path = PathBuf::from(&source_path);
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let mut last_reported = 0u64;

    let res = tokio::task::spawn_blocking(move || {
        import_chatgpt_export_with_progress_cancellable(&store, &path, &cancel_flag, |report| {
            if report.imported_conversations >= last_reported + 25 {
                last_reported = report.imported_conversations;
                progress_state.emit(CoreEvent::Notification {
                    level: NotificationLevel::Info,
                    title: "Importing ChatGPT Export".into(),
                    message: report.summary(),
                });
            }
        })
    })
    .await;

    bridge.abort();

    match res {
        Ok(Ok(report)) if report.cancelled => {
            tracing::info!(
                imported_conversations = report.imported_conversations,
                imported_messages = report.imported_messages,
                skipped_existing = report.skipped_existing,
                skipped_invalid = report.skipped_invalid,
                "ChatGPT import cancelled before completion"
            );
            state.notify(
                NotificationLevel::Warning,
                "ChatGPT Import Cancelled",
                format!(
                    "Import cancelled before completion (partially imported): {}",
                    report.summary()
                ),
            );
            if !state.shutdown.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
            }
        }
        Ok(Ok(report)) => {
            state.clear_tree_cache();
            if !state.shutdown.is_cancelled() && !cancel.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
            }
            state.notify(
                NotificationLevel::Success,
                "ChatGPT Import Complete",
                report.summary(),
            );
        }
        Ok(Err(err)) => {
            if !cancel.is_cancelled() {
                state.notify(
                    NotificationLevel::Error,
                    "ChatGPT Import Failed",
                    format!("{err}"),
                );
            }
        }
        Err(err) => tracing::error!(error = %err, "import_chatgpt task panicked"),
    }
}

pub(super) async fn handle_import_auto(
    state: &Arc<EngineState>,
    source_path: String,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let path = PathBuf::from(&source_path);
    let cancel_flag = cancel.flag();
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move {
        bridge_cancel.cancelled().await;
    });
    let res = tokio::task::spawn_blocking(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(shale_store::StoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to import symlink path: {}", path.display()),
                )));
            }
            Ok(_) => {}
            Err(err) => return Err(shale_store::StoreError::Io(err)),
        }
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        store
            .import_auto_path(&path, ImportOptions::default())
            .map(Some)
    })
    .await;

    bridge.abort();

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(Some(report))) => {
            state.clear_tree_cache();
            let summary_text = report.summary();
            let summary = ImportSummary {
                format: report.format.display_name().to_owned(),
                conversations_imported: report.conversations_imported,
                messages_imported: report.messages_imported,
                skipped: report.skipped,
                warnings: report.warnings,
            };
            state.emit_conversations_loaded().await;
            state.emit_cost_summary().await;
            state.emit(CoreEvent::ImportCompleted { summary });
            state.notify(NotificationLevel::Success, "Import Complete", summary_text);
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Import Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "import_auto task panicked"),
    }
}

/// Saves one imported provider entry, reusing the row in `existing` that has the same
/// endpoint and key slot. If only its key could not be stored, the entry is still saved.
///
/// Problems with the key are added to `warnings`. `refused_accounts` keeps the accounts
/// already reported, because the models of one provider share a key.
fn import_provider_model(
    store: &shale_store::Store,
    secrets: &dyn shale_core::SecretStore,
    existing: &mut Vec<shale_core::ProviderConfig>,
    model: &shale_providers::ImportedProviderModel,
    refused_accounts: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> shale_store::StoreResult<()> {
    let mut config = model
        .to_provider_config()
        .ok_or_else(|| shale_store::StoreError::Import("it has no base URL".to_owned()))?;
    let find_row = |config: &shale_core::ProviderConfig| {
        existing
            .iter()
            .find(|c| {
                c.kind == config.kind
                    && c.base_url == config.base_url
                    && c.keychain_account == config.keychain_account
            })
            .map(|c| c.id)
    };
    let mut row_id = find_row(&config);
    // The user may have pointed a built-in provider at another address. The key in its slot
    // then belongs to that address, so this entry needs a slot of its own.
    let slot_is_taken = row_id.is_none()
        && existing.iter().any(|c| {
            c.keychain_account == config.keychain_account
                && !is_same_endpoint(&c.base_url, &config.base_url)
        });
    if slot_is_taken {
        config.keychain_account = endpoint_keychain_account(config.kind, &config.base_url);
        row_id = find_row(&config);
    }
    let api_key = model.api_key.as_ref().filter(|key| !key.is_empty());
    match row_id {
        Some(id) => config.id = id,
        None if slot_is_taken && api_key.is_none() && config.kind.requires_api_key() => {
            warnings.push(format!(
                "Model `{}`: imported without an API key, because the stored key belongs to a provider with another base URL; enter one in Shale settings",
                model.title
            ));
        }
        None => {}
    }
    store.upsert_provider_config(&config)?;
    if row_id.is_none() {
        existing.push(config.clone());
    }

    if let Some(api_key) = api_key
        && let Err(err) = secrets.set(&config.keychain_account, api_key)
        && !refused_accounts.contains(&config.keychain_account)
    {
        warnings.push(format!(
            "Model `{}`: its API key could not be saved ({err}); enter it in Shale settings",
            model.title
        ));
        refused_accounts.push(config.keychain_account);
    }
    Ok(())
}

pub(super) async fn handle_import_external_config(state: &Arc<EngineState>, source_path: String) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let path_hint = source_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        let path = PathBuf::from(&source_path);
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to read symlink config: {}", path.display()),
            )));
        }
        if !meta.file_type().is_file() {
            return Err(shale_store::StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("external config path is not a regular file: {}", path.display()),
            )));
        }

        let file = std::fs::File::open(&path)?;
        let mut buf = Vec::new();
        let limit = (MAX_CONFIG_IMPORT_BYTES as u64).saturating_add(1);
        file.take(limit).read_to_end(&mut buf)?;
        if buf.len() > MAX_CONFIG_IMPORT_BYTES {
            return Err(shale_store::StoreError::Import(format!(
                "external config file exceeds maximum allowed size of {MAX_CONFIG_IMPORT_BYTES} bytes"
            )));
        }
        let json_str = String::from_utf8(buf).map_err(|_| {
            shale_store::StoreError::Import("external config file is not valid UTF-8".into())
        })?;

        let imported = detect_and_import_external_config(Some(&path_hint), &json_str)
            .map_err(|e| shale_store::StoreError::Import(e.to_string()))?;

        let source_app = imported.source.display_name().to_owned();
        let mut warnings = imported.warnings;
        let mut rehydrated_servers = Vec::with_capacity(imported.mcp_servers.len());

        for srv in imported.mcp_servers {
            let mut full_cfg = srv.to_mcp_server_config();
            // Merge extracted secret env/headers transiently ONLY to hand them to
            // `Store::upsert_mcp_server`, which writes all values exclusively into
            // `SecretStore` and strips every secret from SQLite `transport_json`.
            match &mut full_cfg.transport {
                McpTransport::Stdio { env, .. } => {
                    for (k, secret) in &srv.secret_env_vars {
                        env.insert(k.clone(), secret.expose().to_owned());
                    }
                }
                McpTransport::Http { headers, .. } => {
                    for (k, secret) in &srv.secret_headers {
                        headers.insert(k.clone(), secret.expose().to_owned());
                    }
                }
            }
            // One refused keychain write must not stop the remaining entries, or the ones
            // already saved would only appear after a restart.
            if let Err(err) = store.upsert_mcp_server(&full_cfg) {
                warnings.push(format!(
                    "MCP server `{}` was not imported: {err}",
                    full_cfg.name
                ));
                continue;
            }
            let rehydrated = store.get_mcp_server(&full_cfg.id).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "could not read back an imported MCP server");
                full_cfg
            });
            rehydrated_servers.push(rehydrated);
        }

        let mut providers_imported = 0usize;
        if !imported.provider_models.is_empty() {
            match store.list_provider_configs() {
                Ok(mut existing) => {
                    let mut refused_accounts = Vec::new();
                    for pm in &imported.provider_models {
                        match import_provider_model(
                            &store,
                            secrets.as_ref(),
                            &mut existing,
                            pm,
                            &mut refused_accounts,
                            &mut warnings,
                        ) {
                            Ok(()) => providers_imported += 1,
                            Err(err) => warnings
                                .push(format!("Model `{}` was not imported: {err}", pm.title)),
                        }
                    }
                }
                Err(err) => warnings.push(format!("No provider was imported: {err}")),
            }
        }

        Ok::<_, shale_store::StoreError>((
            source_app,
            rehydrated_servers,
            providers_imported,
            warnings,
        ))
    })
    .await;

    match res {
        Ok(Ok((source_app, rehydrated_servers, providers_imported, warnings))) => {
            let mcp_servers_imported = rehydrated_servers.len();
            for srv in rehydrated_servers {
                state.mcp.upsert_server(srv).await;
            }
            if mcp_servers_imported > 0 {
                state.emit_mcp_snapshot();
            }
            if providers_imported > 0 {
                state.invalidate_provider_cache();
                state.emit_providers_updated().await;
            }
            state.emit(CoreEvent::ExternalConfigImported {
                source_app: source_app.clone(),
                mcp_servers_imported,
                providers_imported,
            });
            // Import warnings name servers and keys but never contain env or header values.
            for warning in &warnings {
                tracing::warn!(source_app = %source_app, warning = %warning, "external config import warning");
            }
            let mut message = format!(
                "Imported {mcp_servers_imported} MCP server{} and {providers_imported} provider{}.",
                if mcp_servers_imported == 1 { "" } else { "s" },
                if providers_imported == 1 { "" } else { "s" },
            );
            // Listed in full: the log goes to stdout, which most users never see.
            for warning in &warnings {
                message.push('\n');
                message.push_str(warning);
            }
            state.notify(
                if warnings.is_empty() {
                    NotificationLevel::Success
                } else {
                    NotificationLevel::Warning
                },
                format!("Imported {source_app} Config"),
                message,
            );
        }
        Ok(Err(err)) => {
            state.invalidate_provider_cache();
            state.notify(
                NotificationLevel::Error,
                "External Config Import Failed",
                format!("{err}"),
            );
        }
        Err(err) => {
            state.invalidate_provider_cache();
            tracing::error!(error = %err, "import_external_config task panicked");
        }
    }
}

pub(super) fn dispatch_export_artifact(
    state: &Arc<EngineState>,
    filename: String,
    content: String,
) {
    let s = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let safe_name =
        shale_core::sanitize_artifact_filename(&filename, None, shale_core::ArtifactKind::Code);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(&safe_name, &mut hasher);
    let task_key =
        super::scheduler::BackgroundTaskKey::ExportArtifact(std::hash::Hasher::finish(&hasher));
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let res = tokio::task::spawn_blocking(move || {
            let base = default_export_dir(export_dir_override.as_deref());
            let target = base.join(&safe_name);
            write_private_file_atomic(&target, content.as_bytes())?;
            Ok::<_, shale_store::StoreError>(target)
        })
        .await;
        match res {
            Ok(Ok(path)) => {
                s.notify(
                    NotificationLevel::Success,
                    "Artifact Saved",
                    format!("Saved artifact to {}", path.display()),
                );
            }
            Ok(Err(err)) => {
                s.notify(
                    NotificationLevel::Error,
                    "Artifact Save Failed",
                    format!("Could not save artifact: {err}"),
                );
            }
            Err(err) => {
                s.notify(
                    NotificationLevel::Error,
                    "Artifact Save Failed",
                    format!("Artifact export task failed: {err}"),
                );
            }
        }
    }) {
        tracing::debug!(
            filename = %filename,
            "deduplicated in-flight ExportArtifact request"
        );
    }
}
