use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use shale_core::{
    Attachment, ConversationId, CoreEvent, ExportFormat, ImportSummary, McpServerConfig,
    McpTransport, NotificationLevel,
};
use shale_providers::{
    ExternalConfigImport, MAX_CONFIG_IMPORT_BYTES, detect_and_import_external_config,
};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
use shale_store::repo::McpServerImport;
use shale_store::{
    ImportOptions, export_conversation_json, export_conversation_markdown,
    write_private_file_atomic,
};

use super::mcp::prune_saved_always_allow_for_server;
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

/// What an external config import has written so far.
#[derive(Default)]
struct StoredExternalConfig {
    added_servers: Vec<McpServerConfig>,
    /// `(requested id, assigned id)` for servers whose id was already taken.
    renamed_servers: Vec<(String, String)>,
    /// Servers that were already configured identically.
    unchanged_servers: usize,
    providers_imported: usize,
}

/// Writes an imported config to the stores. Each entry commits on its own, so
/// `stored` is filled in as it goes and stays accurate when a later entry fails.
fn store_external_config(
    store: &Store,
    secrets: &dyn SecretStore,
    imported: ExternalConfigImport,
    stored: &mut StoredExternalConfig,
) -> shale_store::StoreResult<()> {
    for srv in imported.mcp_servers {
        let mut full_cfg = srv.to_mcp_server_config();
        // Merge extracted secret env/headers transiently ONLY to hand them to
        // `Store::import_mcp_server`, which writes all values exclusively into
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
        match store.import_mcp_server(&full_cfg)? {
            McpServerImport::Added(added) => {
                if added.id != full_cfg.id {
                    stored.renamed_servers.push((full_cfg.id, added.id.clone()));
                }
                stored.added_servers.push(added);
            }
            McpServerImport::AlreadyPresent(_) => stored.unchanged_servers += 1,
        }
    }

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
            stored.providers_imported += 1;
        }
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
        let mut stored = StoredExternalConfig::default();
        let result = store_external_config(&store, secrets.as_ref(), imported, &mut stored);
        Ok::<_, shale_store::StoreError>((source_app, stored, result))
    })
    .await;

    match res {
        Ok(Ok((source_app, stored, result))) => {
            let StoredExternalConfig {
                added_servers,
                renamed_servers,
                unchanged_servers,
                providers_imported,
            } = stored;
            let mcp_servers_imported = added_servers.len();
            // Servers stored before a later entry failed are settled too: a retry
            // or restart sees them as existing servers and would not do it.
            for srv in added_servers {
                // Drop grants left over from an earlier server with this id, so
                // the imported one always starts without "Always allow" tools.
                prune_saved_always_allow_for_server(state, &srv.id).await;
                state.mcp.upsert_server(srv).await;
            }
            if mcp_servers_imported > 0 {
                state.emit_mcp_snapshot();
            }
            // A failure can also leave a new key without its provider row.
            if providers_imported > 0 || result.is_err() {
                state.invalidate_provider_cache();
                state.emit_providers_updated().await;
            }
            let renames = (!renamed_servers.is_empty()).then(|| {
                let renames = renamed_servers
                    .iter()
                    .map(|(requested, assigned)| format!("`{requested}` as `{assigned}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    " Existing servers were not replaced; added {renames}. Imported servers do not reuse stored secrets or tool approvals."
                )
            });
            if let Err(err) = result {
                let mut message = err.to_string();
                if mcp_servers_imported > 0 || providers_imported > 0 {
                    message.push_str(&format!(
                        " (after importing {mcp_servers_imported} MCP server{} and {providers_imported} provider{}).",
                        if mcp_servers_imported == 1 { "" } else { "s" },
                        if providers_imported == 1 { "" } else { "s" },
                    ));
                }
                message.push_str(renames.as_deref().unwrap_or_default());
                state.notify(
                    NotificationLevel::Error,
                    "External Config Import Failed",
                    message,
                );
                return;
            }
            state.emit(CoreEvent::ExternalConfigImported {
                source_app: source_app.clone(),
                mcp_servers_imported,
                providers_imported,
            });
            let mut message = format!(
                "Imported {mcp_servers_imported} MCP server{} and {providers_imported} provider{}.",
                if mcp_servers_imported == 1 { "" } else { "s" },
                if providers_imported == 1 { "" } else { "s" },
            );
            if unchanged_servers > 0 {
                message.push_str(&format!(
                    " {unchanged_servers} MCP server{} already configured and left unchanged.",
                    if unchanged_servers == 1 {
                        " was"
                    } else {
                        "s were"
                    },
                ));
            }
            let level = if let Some(renames) = renames {
                message.push_str(&renames);
                NotificationLevel::Warning
            } else {
                NotificationLevel::Success
            };
            state.notify(level, format!("Imported {source_app} Config"), message);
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

/// Writes `bytes` to `target`, or to `name (2).ext`, `name (3).ext` and so on when that
/// name is taken, and returns the path that was written.
///
/// Providers reuse names such as `generated-1.png`, so replacing a file here would lose
/// an image that was saved earlier.
fn write_image_to_free_name(target: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    const MAX_NUMBERED_NAME: u32 = 9_999;

    if let Some(parent) = target.parent() {
        let mut folder = std::fs::DirBuilder::new();
        folder.recursive(true);
        // As in `write_private_file_atomic`: a new export folder is private.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(parent)?;
    }
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let extension = target.extension().unwrap_or_default().to_string_lossy();
    for number in 1..=MAX_NUMBERED_NAME {
        let candidate = if number == 1 {
            target.to_path_buf()
        } else {
            target.with_file_name(format!("{stem} ({number}).{extension}"))
        };
        // The OS lets only one writer create a name, so this claims it even while other
        // images are being saved. The write below replaces only our empty placeholder.
        match std::fs::File::create_new(&candidate) {
            Ok(_placeholder) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
        if let Err(err) = write_private_file_atomic(&candidate, bytes) {
            let _ = std::fs::remove_file(&candidate);
            return Err(std::io::Error::other(err));
        }
        return Ok(candidate);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free file name left for {}", target.display()),
    ))
}

/// Writes a generated image to the export folder without replacing an existing file.
pub(super) fn dispatch_save_image(state: &Arc<EngineState>, attachment: Box<Attachment>) {
    let s = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let task_key = super::scheduler::BackgroundTaskKey::SaveImage(attachment.id);
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let res = tokio::task::spawn_blocking(move || {
            let bytes = attachment
                .data_base64
                .as_deref()
                .filter(|_| attachment.kind == shale_core::AttachmentKind::Image)
                .and_then(shale_core::decode_base64)
                .filter(|bytes| !bytes.is_empty())
                .ok_or_else(|| "the image data is missing or damaged".to_owned())?;
            // The extension follows the image type, never the stored name: imported
            // chats can carry any name.
            let extension = match attachment.mime_type.as_str() {
                "image/png" => "png",
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                "image/gif" => "gif",
                other => return Err(format!("unsupported image type `{other}`")),
            };
            let stem = Path::new(&attachment.name)
                .file_stem()
                .map_or_else(|| "image".into(), |s| s.to_string_lossy());
            let safe_name = shale_core::sanitize_artifact_filename(
                &format!("{stem}.{extension}"),
                None,
                shale_core::ArtifactKind::Code,
            );
            let target = default_export_dir(export_dir_override.as_deref()).join(safe_name);
            write_image_to_free_name(&target, &bytes).map_err(|err| err.to_string())
        })
        .await
        .unwrap_or_else(|err| Err(format!("image save task failed: {err}")));
        match res {
            Ok(path) => s.notify(
                NotificationLevel::Success,
                "Image Saved",
                format!("Saved image to {}", path.display()),
            ),
            Err(err) => s.notify(
                NotificationLevel::Error,
                "Image Save Failed",
                format!("Could not save image: {err}"),
            ),
        }
    }) {
        tracing::debug!("deduplicated in-flight SaveImage request");
    }
}
