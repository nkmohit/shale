use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{
    ConversationId, CoreEvent, ExportFormat, ImportSummary, McpTransport, NotificationLevel,
};
use shale_providers::{MAX_CONFIG_IMPORT_BYTES, detect_and_import_external_config};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
use shale_store::{
    ImportOptions, export_conversation_json, export_conversation_markdown,
    write_private_file_atomic, write_private_file_unique,
};

use super::scheduler::BackgroundTaskCancel;
use super::*;

pub(super) async fn handle_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination_path: String,
    overwrite_existing: bool,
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
        // Save dialogs return absolute paths. Any other path is a default or a bare name
        // that nobody confirmed, so it never replaces a file even if the flag is set.
        let written = if overwrite_existing && Path::new(destination_path.trim()).is_absolute() {
            write_private_file_atomic(&resolved, payload.as_bytes())?;
            resolved.clone()
        } else if is_generated_export_name(&destination_path, &tree.conversation().title, format) {
            write_generated_file(&resolved, "conversation", payload.as_bytes())?
        } else {
            write_private_file_unique(&resolved, payload.as_bytes())?
        };
        Ok::<_, shale_store::StoreError>(Some((resolved, written)))
    })
    .await;

    bridge.abort();

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(Some((requested, written)))) => {
            state.notify(
                NotificationLevel::Success,
                "Export Complete",
                format!(
                    "Exported conversation to {}{}",
                    written.display(),
                    kept_existing_note(&requested, &written)
                ),
            );
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Export Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "export task panicked"),
    }
}

/// Returns `true` if the export name comes from the title, not from the user. The settings
/// page sends the default name as a bare name when the destination field is empty.
fn is_generated_export_name(destination: &str, title: &str, format: ExportFormat) -> bool {
    let destination = destination.trim();
    destination.is_empty() || destination == sanitize_export_filename(title, format)
}

/// Writes a file whose name Shale generated, without replacing an existing file.
///
/// Some file systems reject names that are valid elsewhere. macOS, for example, refuses
/// characters that are newer than its Unicode tables. The user did not choose the name, so
/// this retries once with an ASCII name instead of failing.
pub(super) fn write_generated_file(
    target: &Path,
    default_stem: &str,
    contents: &[u8],
) -> shale_store::StoreResult<PathBuf> {
    match write_private_file_unique(target, contents) {
        Err(err) if is_rejected_name_error(&err) => {
            let name = target.file_name().unwrap_or_default().to_string_lossy();
            let fallback = shale_core::ascii_fallback_file_name(&name, default_stem);
            tracing::warn!(error = %err, "file system rejected a generated file name");
            write_private_file_unique(target.with_file_name(fallback), contents)
        }
        result => result,
    }
}

/// Returns `true` if the OS refused the file name itself, rather than the folder or disk.
fn is_rejected_name_error(err: &shale_store::StoreError) -> bool {
    use std::io::ErrorKind;
    // `EILSEQ`, "Illegal byte sequence", has no `ErrorKind` of its own.
    const ILLEGAL_BYTE_SEQUENCE: Option<i32> = if cfg!(target_os = "macos") {
        Some(92)
    } else if cfg!(target_os = "linux") {
        Some(84)
    } else {
        None
    };
    let shale_store::StoreError::Io(err) = err else {
        return false;
    };
    // Shale's own refusals, such as a symbolic link at the target, carry no OS error code.
    err.raw_os_error().is_some_and(|code| {
        matches!(
            err.kind(),
            ErrorKind::InvalidFilename | ErrorKind::InvalidInput
        ) || Some(code) == ILLEGAL_BYTE_SEQUENCE
    })
}

/// Explains a numbered file name in a success message. Empty if the requested name was free
/// or was rejected by the file system.
fn kept_existing_note(requested: &Path, written: &Path) -> String {
    match requested.file_name() {
        Some(name) if requested != written && requested.exists() => {
            format!(" (kept the existing file {})", Path::new(name).display())
        }
        _ => String::new(),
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
    let stem = shale_core::export_filename_stem(title).unwrap_or_else(|| "conversation".to_owned());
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
            store.upsert_mcp_server(&full_cfg)?;
            let rehydrated = store.get_mcp_server(&full_cfg.id)?;
            rehydrated_servers.push(rehydrated);
        }

        let mut providers_imported = 0usize;
        if !imported.provider_models.is_empty() {
            let mut existing = store.list_provider_configs()?;
            for pm in imported.provider_models {
                let Some(mut pcfg) = pm.to_provider_config() else {
                    continue;
                };
                if let Some(ref api_key) = pm.api_key
                    && !api_key.is_empty()
                {
                    secrets.set(&pcfg.keychain_account, api_key)?;
                }
                if let Some(matched) = existing.iter().find(|c| {
                    c.kind == pcfg.kind
                        && c.base_url == pcfg.base_url
                        && c.keychain_account == pcfg.keychain_account
                }) {
                    pcfg.id = matched.id;
                } else {
                    existing.push(pcfg.clone());
                }
                store.upsert_provider_config(&pcfg)?;
                providers_imported += 1;
            }
        }

        Ok::<_, shale_store::StoreError>((source_app, rehydrated_servers, providers_imported))
    })
    .await;

    match res {
        Ok(Ok((source_app, rehydrated_servers, providers_imported))) => {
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
            state.notify(
                NotificationLevel::Success,
                format!("Imported {source_app} Config"),
                format!(
                    "Imported {mcp_servers_imported} MCP server{} and {providers_imported} provider{}.",
                    if mcp_servers_imported == 1 { "" } else { "s" },
                    if providers_imported == 1 { "" } else { "s" },
                ),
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
    // Include the content: a repeated click is a duplicate, but another artifact with the
    // same name is not, and it gets its own numbered file.
    std::hash::Hash::hash(&(&safe_name, &content), &mut hasher);
    let task_key =
        super::scheduler::BackgroundTaskKey::ExportArtifact(std::hash::Hasher::finish(&hasher));
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let res = tokio::task::spawn_blocking(move || {
            let base = default_export_dir(export_dir_override.as_deref());
            let target = base.join(&safe_name);
            let written = write_generated_file(&target, "artifact", content.as_bytes())?;
            Ok::<_, shale_store::StoreError>((target, written))
        })
        .await;
        match res {
            Ok(Ok((requested, written))) => {
                s.notify(
                    NotificationLevel::Success,
                    "Artifact Saved",
                    format!(
                        "Saved artifact to {}{}",
                        written.display(),
                        kept_existing_note(&requested, &written)
                    ),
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
