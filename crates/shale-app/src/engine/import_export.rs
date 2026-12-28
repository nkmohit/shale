use std::ffi::OsString;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use chrono::Utc;
use shale_core::usage_by_day::{usage_csv, usage_csv_file_name};
use shale_core::{
    Attachment, ConversationId, ConversationTree, CoreEvent, CostPeriod, ExportFormat,
    ExternalAppKind, FileIdentity, HtmlExportOptions, HtmlExportReport, ImportSummary,
    InstructionLayers, McpServerConfig, ModelParams, NotificationLevel, ProviderConfig,
    RedactionCounts, SavePermission, SecretKey, WindowId, is_portal_document, resolve_instructions,
};
use shale_providers::{
    ExternalConfigImport, ImportedProviderModel, MAX_CONFIG_IMPORT_BYTES, current_target_platform,
    detect_and_import_external_config, external_config_path_from_env, is_endpoint_keychain_account,
    is_same_endpoint, own_endpoint_keychain_account,
};
use shale_store::import_chatgpt::import_chatgpt_export_with_progress_cancellable;
use shale_store::repo::McpServerImport;
use shale_store::{
    HtmlExport, ImportOptions, PermittedWrite, Store, StoreError, export_conversation_html,
    export_conversation_json, export_conversation_markdown, html_export_title,
    permission_for_existing_file, write_permitted_file, write_private_file_unique,
    write_untrusted_file_unique,
};

use super::costs::{local_day_of, local_offset_at};
use super::image_metadata::clean_base64_image;
use super::mcp::prune_saved_always_allow_for_server;
use super::scheduler::BackgroundTaskCancel;
use super::secret_upgrade::SessionOnly;
use super::*;

/// Why the Flatpak refuses a destination that the user did not choose in a file dialog.
const SANDBOX_NEEDS_DIALOG: &str = "the Flatpak version of Shale can only save where you choose in a file dialog. Click Browse… in Settings → Data → Export current chat, then export again";

pub(super) fn sandbox_refusal(reason: &str) -> shale_store::StoreError {
    shale_store::StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        reason,
    ))
}

/// Names a file for the user. The folders of a portal path are not the real ones.
fn shown_path(path: &Path) -> String {
    match path.file_name() {
        Some(name) if is_portal_document(path) => {
            format!("{} in the folder you chose", Path::new(name).display())
        }
        _ => path.display().to_string(),
    }
}

/// Where a conversation export is written.
pub(super) enum ExportDestination {
    /// A typed path or default file name, resolved by [`resolve_export_path`].
    Requested(String),
    /// The path a save dialog returned, used unchanged. Replaces only what `permission` names.
    Picked {
        path: PathBuf,
        permission: SavePermission,
        /// The window that is asked if another file is there.
        window_id: WindowId,
    },
}

/// What the blocking part of a conversation export did.
enum ExportOutcome {
    Cancelled,
    Written {
        requested: PathBuf,
        written: PathBuf,
        redactions: RedactionCounts,
    },
    /// The user has not agreed to replace the file at this path. Nothing was written.
    NeedsReplaceConfirmation {
        path: PathBuf,
        existing: FileIdentity,
        window_id: WindowId,
    },
    WriteFailed {
        path: PathBuf,
        error: shale_store::StoreError,
    },
}

/// Finds out what a save dialog that has just closed allows, and tells its window.
pub(super) fn dispatch_check_save_destination(
    state: &Arc<EngineState>,
    window_id: WindowId,
    request_id: u64,
    destination: PathBuf,
) {
    let state = Arc::clone(state);
    // Runs at once and not in a lane: a file that appears before the look would count as the one
    // that the dialog asked about.
    tokio::task::spawn_blocking(move || {
        let permission = permission_for_existing_file(&destination);
        state.emit(CoreEvent::SaveDestinationChecked {
            window_id,
            request_id,
            permission,
        });
    });
}

/// Starts a conversation export unless one is already running for the same conversation.
pub(super) fn dispatch_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination: ExportDestination,
) {
    let s = Arc::clone(state);
    if !state.try_spawn_background_task(
        super::scheduler::BackgroundTaskKey::ExportConversation(conversation_id),
        move |cancel| async move {
            handle_export_conversation(&s, conversation_id, format, destination, cancel).await;
        },
    ) {
        tracing::debug!(
            %conversation_id,
            "deduplicated in-flight ExportConversation request"
        );
        // The view has already cleared a picked destination, so silence would look like success.
        if !state.shutdown.is_cancelled() {
            state.notify(
                NotificationLevel::Warning,
                "Export already running",
                "This chat is still being exported, so the new export was not started. Try again when it is done.".to_owned(),
            );
        }
    }
}

/// Maximum number of chats exported in a single bulk export request.
const MAX_BULK_EXPORT_CONVERSATIONS: usize = 500;

/// Creates a new private subdirectory under `base` without overwriting existing entries.
fn create_unique_export_dir(base: &Path, stem: &str) -> shale_store::StoreResult<PathBuf> {
    #[cfg(windows)]
    shale_store::windows_acl::create_private_dir_all(base)?;
    #[cfg(not(windows))]
    std::fs::create_dir_all(base)?;
    for number in 1u32..=9_999 {
        let name = if number == 1 {
            stem.to_owned()
        } else {
            format!("{stem} ({number})")
        };
        let candidate = base.join(name);
        #[cfg(windows)]
        let created = shale_store::windows_acl::create_private_dir(&candidate);
        #[cfg(not(windows))]
        let created = {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(&candidate)
        };
        match created {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(shale_store::StoreError::Io(err)),
        }
    }
    Err(shale_store::StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free export folder name left in {}", base.display()),
    )))
}

/// Starts a tracked, cancellable bulk chat export unless one is already running.
pub(super) fn dispatch_bulk_export_conversations(
    state: &Arc<EngineState>,
    conversation_ids: Vec<ConversationId>,
    format: ExportFormat,
) {
    if conversation_ids.is_empty() {
        return;
    }
    let mut seen = std::collections::HashSet::with_capacity(conversation_ids.len());
    let unique_ids: Vec<ConversationId> = conversation_ids
        .into_iter()
        .filter(|id| seen.insert(*id))
        .collect();
    if unique_ids.is_empty() {
        return;
    }
    if unique_ids.len() > MAX_BULK_EXPORT_CONVERSATIONS {
        state.notify(
            NotificationLevel::Warning,
            "Selection too large to export",
            format!(
                "Select at most {MAX_BULK_EXPORT_CONVERSATIONS} chats at a time (you selected {}).",
                unique_ids.len()
            ),
        );
        return;
    }
    if state.config.flatpak_sandbox {
        state.notify(
            NotificationLevel::Warning,
            "Export failed",
            sandbox_refusal(SANDBOX_NEEDS_DIALOG).to_string(),
        );
        return;
    }
    let s = Arc::clone(state);
    if !state.try_spawn_background_task_with_release(
        super::scheduler::BackgroundTaskKey::BulkExportConversations,
        move |cancel, release| async move {
            handle_bulk_export_conversations(&s, unique_ids, format, cancel, Some(release)).await;
        },
    ) {
        tracing::debug!("deduplicated in-flight BulkExportConversations request");
        if !state.shutdown.is_cancelled() {
            state.notify(
                NotificationLevel::Warning,
                "Bulk export already running",
                "Another bulk export is still running, so the new export was not started. Try again when it finishes.".to_owned(),
            );
        }
    }
}

pub(super) async fn handle_bulk_export_conversations(
    state: &Arc<EngineState>,
    unique_ids: Vec<ConversationId>,
    format: ExportFormat,
    cancel: BackgroundTaskCancel,
    release: Option<super::scheduler::BackgroundTaskRelease>,
) {
    if cancel.is_cancelled() {
        return;
    }
    let export_dir_override = state.config.export_dir_override.clone();
    let task_state = Arc::clone(state);
    let blocking_cancel = cancel.clone();
    let res = tokio::task::spawn_blocking(move || {
        if blocking_cancel.is_cancelled() {
            return Ok::<_, shale_store::StoreError>(None);
        }
        let base_dir = default_export_dir(export_dir_override.as_deref());
        let stamp = Utc::now().format("%Y-%m-%d-%H%M%S");
        let batch_dir = create_unique_export_dir(&base_dir, &format!("shale-export-{stamp}"))?;
        let mut exported = 0usize;
        let mut failed = 0usize;
        let mut first_error: Option<String> = None;
        let mut total_redactions = RedactionCounts::default();
        for id in unique_ids {
            if blocking_cancel.is_cancelled() {
                return Ok(None);
            }
            let result = (|| -> shale_store::StoreResult<RedactionCounts> {
                let mut tree = match task_state.cached_tree_clone(id) {
                    Some(tree) => tree,
                    None => task_state.load_tree_blocking(id)?,
                };
                task_state.overlay_live_stream_onto_tree(id, &mut tree);
                if format == ExportFormat::Json
                    && tree.conversation().model_params.is_none()
                    && task_state.store.is_local_conversation(id)?
                {
                    tree.conversation_mut().model_params = Some(ModelParams {
                        local_only: true,
                        ..ModelParams::default()
                    });
                }
                let title = export_title(&tree, format);
                let target = batch_dir.join(sanitize_export_filename(&title, format));
                let (payload, redactions) = render_export(&task_state.store, &tree, format)?;
                if blocking_cancel.is_cancelled() {
                    return Ok(RedactionCounts::default());
                }
                write_generated_file(&target, "conversation", payload.as_bytes(), false)?;
                Ok(redactions)
            })();
            if blocking_cancel.is_cancelled() {
                return Ok(None);
            }
            match result {
                Ok(redactions) => {
                    exported += 1;
                    add_redaction_counts(&mut total_redactions, redactions);
                }
                Err(err) => {
                    tracing::warn!(%id, error = %err, "bulk export failed for chat");
                    if first_error.is_none() {
                        first_error = Some(err.to_string());
                    }
                    failed += 1;
                }
            }
        }
        Ok(Some((
            batch_dir,
            exported,
            failed,
            first_error,
            total_redactions,
        )))
    })
    .await;

    if cancel.is_cancelled() {
        return;
    }
    if let Some(release) = release {
        release.release();
    }
    match res {
        Ok(Ok(None)) => {}
        Ok(Ok(Some((batch_dir, exported, 0, _, redactions)))) => {
            let redaction_note = bulk_html_redaction_note(format, exported, redactions);
            state.notify(
                NotificationLevel::Success,
                "Bulk export complete",
                format!(
                    "Exported {exported} chat{} to {}.{redaction_note}",
                    if exported == 1 { "" } else { "s" },
                    shown_path(&batch_dir)
                ),
            );
        }
        Ok(Ok(Some((batch_dir, exported, failed, first_error, redactions)))) => {
            let redaction_note = bulk_html_redaction_note(format, exported, redactions);
            let detail = first_error
                .map(|err| format!(" First error: {err}"))
                .unwrap_or_default();
            state.notify(
                NotificationLevel::Warning,
                "Bulk export finished with errors",
                format!(
                    "Exported {exported} chat{} to {}, failed {failed}.{redaction_note}{detail}",
                    if exported == 1 { "" } else { "s" },
                    shown_path(&batch_dir)
                ),
            );
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "bulk export failed to prepare folder");
            state.notify(
                NotificationLevel::Error,
                "Bulk export failed",
                format!("Could not create export folder: {err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "bulk_export_conversations panicked"),
    }
}

async fn handle_export_conversation(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    format: ExportFormat,
    destination: ExportDestination,
    cancel: BackgroundTaskCancel,
) {
    if cancel.is_cancelled() {
        return;
    }
    let cached = state.cached_tree_clone(conversation_id);
    let state_for_overlay = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let flatpak_sandbox = state.config.flatpak_sandbox;
    let blocking_cancel = cancel.clone();
    let res = tokio::task::spawn_blocking(move || {
        if blocking_cancel.is_cancelled() {
            return Ok(ExportOutcome::Cancelled);
        }
        // The write would succeed, but only inside the sandbox.
        match &destination {
            ExportDestination::Requested(_) if flatpak_sandbox => {
                return Err(sandbox_refusal(SANDBOX_NEEDS_DIALOG));
            }
            ExportDestination::Picked {
                path,
                permission: SavePermission::KeepBoth,
                ..
            } if is_portal_document(path) => {
                return Err(sandbox_refusal(
                    "only the file name that you chose can be saved. Click Browse… and choose another name",
                ));
            }
            _ => {}
        }
        let mut tree = match cached {
            Some(tree) => tree,
            None => state_for_overlay.load_tree_blocking(conversation_id)?,
        };
        if blocking_cancel.is_cancelled() {
            return Ok(ExportOutcome::Cancelled);
        }
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        // A chat without parameters can be local through its preset, which is not in the file.
        if format == ExportFormat::Json
            && tree.conversation().model_params.is_none()
            && state_for_overlay.store.is_local_conversation(conversation_id)?
        {
            tree.conversation_mut().model_params = Some(ModelParams {
                local_only: true,
                ..ModelParams::default()
            });
        }
        let title = export_title(&tree, format);
        let resolved = match &destination {
            ExportDestination::Requested(raw) => {
                resolve_export_path(raw, &title, format, export_dir_override.as_deref())?
            }
            ExportDestination::Picked { path, .. } => path.clone(),
        };
        let (payload, redactions) = render_export(&state_for_overlay.store, &tree, format)?;
        if blocking_cancel.is_cancelled() {
            return Ok(ExportOutcome::Cancelled);
        }
        let result = match &destination {
            ExportDestination::Picked {
                permission,
                window_id,
                ..
            } => match write_permitted_file(&resolved, payload.as_bytes(), permission) {
                Ok(PermittedWrite::Written(written)) => Ok(written),
                Ok(PermittedWrite::Taken(existing)) => {
                    return Ok(ExportOutcome::NeedsReplaceConfirmation {
                        path: resolved,
                        existing,
                        window_id: *window_id,
                    });
                }
                Err(error) => Err(error),
            },
            ExportDestination::Requested(raw) if is_generated_export_name(raw, &title, format) => {
                write_generated_file(&resolved, "conversation", payload.as_bytes(), false)
            }
            ExportDestination::Requested(_) => {
                write_private_file_unique(&resolved, payload.as_bytes())
            }
        };
        Ok::<_, shale_store::StoreError>(match result {
            Ok(written) => ExportOutcome::Written {
                requested: resolved,
                written,
                redactions,
            },
            Err(error) => ExportOutcome::WriteFailed {
                path: resolved,
                error,
            },
        })
    })
    .await;

    if cancel.is_cancelled() {
        return;
    }
    match res {
        Ok(Ok(ExportOutcome::Written {
            requested,
            written,
            redactions,
        })) => {
            let mut message = format!(
                "Exported conversation to {}{}",
                shown_path(&written),
                kept_existing_note(&requested, &written)
            );
            if let ExportFormat::Html(options) = format {
                message.push_str(&report_html_export(
                    state,
                    conversation_id,
                    options,
                    redactions,
                    &written,
                ));
            }
            state.notify(NotificationLevel::Success, "Export Complete", message);
        }
        Ok(Ok(ExportOutcome::Cancelled)) => {}
        Ok(Ok(ExportOutcome::NeedsReplaceConfirmation {
            path,
            existing,
            window_id,
        })) => {
            state.emit(CoreEvent::ExportNeedsReplaceConfirmation {
                window_id,
                conversation_id,
                format,
                destination: path,
                existing,
            });
        }
        // Names the path, because the view no longer shows a picked destination.
        Ok(Ok(ExportOutcome::WriteFailed { path, error })) => state.notify(
            NotificationLevel::Error,
            "Export Failed",
            format!("Could not write {}: {error}", shown_path(&path)),
        ),
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Export Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "export task panicked"),
    }
}

/// Returns the title that names the exported file. The name is shared too, so for HTML it must
/// not hold what redaction removes.
fn export_title(tree: &ConversationTree, format: ExportFormat) -> String {
    match format {
        ExportFormat::Html(options) => html_export_title(tree, &options),
        ExportFormat::Markdown | ExportFormat::Json => tree.conversation().title.clone(),
    }
}

/// Returns the contents of the exported file and what redaction replaced in them.
fn render_export(
    store: &Store,
    tree: &ConversationTree,
    format: ExportFormat,
) -> shale_store::StoreResult<(String, RedactionCounts)> {
    Ok(match format {
        ExportFormat::Markdown => (
            export_conversation_markdown(tree),
            RedactionCounts::default(),
        ),
        ExportFormat::Json => {
            let mut hydrated = tree.clone();
            store.hydrate_tree(&mut hydrated)?;
            (
                export_conversation_json(&hydrated)?,
                RedactionCounts::default(),
            )
        }
        ExportFormat::Html(options) => {
            let export = render_html_export(store, tree, &options)?;
            (export.html, export.redactions)
        }
    })
}

/// Tells the views about a saved HTML file and returns what to add to the notification.
fn report_html_export(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    options: HtmlExportOptions,
    redactions: RedactionCounts,
    written: &Path,
) -> String {
    state.emit(CoreEvent::HtmlExportReported {
        report: HtmlExportReport {
            conversation_id,
            options,
            redactions,
            saved_path: Some(written.display().to_string()),
        },
    });
    if options.redact {
        format!(
            ". Redaction replaced: {}. Read the file before you share it.",
            redactions.summary()
        )
    } else {
        String::new()
    }
}

fn add_redaction_counts(total: &mut RedactionCounts, added: RedactionCounts) {
    let RedactionCounts {
        keys,
        folder_paths,
        mail_addresses,
        web_address_details,
    } = added;
    total.keys = total.keys.saturating_add(keys);
    total.folder_paths = total.folder_paths.saturating_add(folder_paths);
    total.mail_addresses = total.mail_addresses.saturating_add(mail_addresses);
    total.web_address_details = total
        .web_address_details
        .saturating_add(web_address_details);
}

/// Formats the redaction summary appended to a bulk HTML export notification.
fn bulk_html_redaction_note(
    format: ExportFormat,
    exported: usize,
    redactions: RedactionCounts,
) -> String {
    match format {
        ExportFormat::Html(options) if options.redact && exported > 0 => {
            let reminder = if exported == 1 {
                "Read the file before you share it."
            } else {
                "Read the files before you share them."
            };
            format!(" Redaction replaced: {}. {reminder}", redactions.summary())
        }
        _ => String::new(),
    }
}

/// Counts what an HTML export with `options` would redact, without writing a file.
///
/// It renders the whole export, so the count is the one that the saved file will have.
pub(super) async fn handle_count_html_export_redactions(
    state: &Arc<EngineState>,
    conversation_id: ConversationId,
    options: HtmlExportOptions,
    cancel: BackgroundTaskCancel,
) {
    let cached = state.cached_tree_clone(conversation_id);
    let store = Arc::clone(&state.store);
    let state_for_overlay = Arc::clone(state);
    let result = tokio::task::spawn_blocking(move || {
        let mut tree = match cached {
            Some(tree) => tree,
            None => store.load_tree(conversation_id)?,
        };
        state_for_overlay.overlay_live_stream_onto_tree(conversation_id, &mut tree);
        render_html_export(&store, &tree, &options)
    })
    .await;
    if cancel.is_cancelled() {
        return;
    }
    match result {
        Ok(Ok(export)) => state.emit(CoreEvent::HtmlExportReported {
            report: HtmlExportReport {
                conversation_id,
                options,
                redactions: export.redactions,
                saved_path: None,
            },
        }),
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Count Failed", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "redaction count task panicked"),
    }
}

/// Renders the HTML export with the instructions that the chat uses now.
fn render_html_export(
    store: &Store,
    tree: &ConversationTree,
    options: &HtmlExportOptions,
) -> shale_store::StoreResult<HtmlExport> {
    let conversation = tree.conversation();
    let load_preset = |id| match store.get_preset(id) {
        Ok(preset) => Ok(Some(preset)),
        // The preset was deleted after the conversation was loaded.
        Err(StoreError::NotFound { .. }) => Ok(None),
        Err(err) => Err(err),
    };
    let folder_preset_id = conversation.folder_preset_id();
    let folder_preset = folder_preset_id.map(load_preset).transpose()?.flatten();
    // Saved parameters hold the prompt of the chat, also if it is empty. The preset may have
    // been edited since.
    let preset_id = conversation
        .preset_id
        .filter(|_| conversation.model_params.is_none() && folder_preset_id.is_none());
    let preset = preset_id.map(load_preset).transpose()?.flatten();
    let system_prompt = resolve_instructions(InstructionLayers {
        chat_prompt: conversation
            .model_params
            .as_ref()
            .and_then(|params| params.system_prompt.as_deref()),
        folder: conversation.active_folder_context(),
        folder_preset: folder_preset.as_ref(),
        preset: preset.as_ref(),
    })
    .system_prompt();
    // Older and imported conversations can hold pictures with their original metadata.
    let clean_picture = |data: &str| Ok(clean_base64_image(data)?.map(|image| image.data_base64));
    let mut hydrated;
    let export_tree = if options.attachments {
        hydrated = tree.clone();
        store.hydrate_tree(&mut hydrated)?;
        &hydrated
    } else {
        tree
    };
    Ok(export_conversation_html(
        export_tree,
        system_prompt.as_deref(),
        options,
        &clean_picture,
    ))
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
///
/// Set `is_untrusted` for content that a model made, to mark the file as a download.
pub(super) fn write_generated_file(
    target: &Path,
    default_stem: &str,
    contents: &[u8],
    is_untrusted: bool,
) -> shale_store::StoreResult<PathBuf> {
    let write = |path: &Path| {
        if is_untrusted {
            write_untrusted_file_unique(path, contents)
        } else {
            write_private_file_unique(path, contents)
        }
    };
    match write(target) {
        Err(err) if is_rejected_name_error(&err) => {
            let name = target.file_name().unwrap_or_default().to_string_lossy();
            let fallback = shale_core::ascii_fallback_file_name(&name, default_stem);
            tracing::warn!(error = %err, "file system rejected a generated file name");
            write(&target.with_file_name(fallback))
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
        ExportFormat::Html(_) => "html",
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
                state.clear_deletion_marks_of_stored_conversations().await;
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
            }
        }
        Ok(Ok(report)) => {
            state.clear_tree_cache();
            state.clear_deletion_marks_of_stored_conversations().await;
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
            // Batches saved before the failure stay stored.
            state.clear_deletion_marks_of_stored_conversations().await;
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
    expected_file: Option<FileIdentity>,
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
    // Large exports report every few conversations; limit how often that updates the
    // progress toast, which the UI replaces in place.
    const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_secs(2);
    let mut last_notified: Option<Instant> = None;

    let res = tokio::task::spawn_blocking(move || {
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        let (file, _) = shale_store::db::open_regular_file_nofollow(&path, expected_file.as_ref())?;
        if cancel_flag.load(Ordering::Acquire) {
            return Ok(None);
        }
        store
            .import_auto_open_file_with_progress_cancellable(
                file,
                &path,
                ImportOptions::default(),
                &cancel_flag,
                |report| {
                    if last_notified.is_some_and(|at| at.elapsed() < PROGRESS_NOTIFY_INTERVAL) {
                        return;
                    }
                    last_notified = Some(Instant::now());
                    progress_state.notify(
                        NotificationLevel::Info,
                        format!("Importing {} Export", report.format),
                        report.summary(),
                    );
                },
            )
            .map(Some)
    })
    .await;

    bridge.abort();

    match res {
        Ok(Ok(Some(report))) if report.cancelled => {
            let ratings_imported = report.ratings_imported;
            state.clear_tree_cache();
            state.notify(
                NotificationLevel::Warning,
                "Import Cancelled",
                format!(
                    "Import cancelled before completion (partially imported): {}",
                    report.summary()
                ),
            );
            state.clear_deletion_marks_of_stored_conversations().await;
            if !state.shutdown.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
                if ratings_imported > 0 {
                    state.dispatch_rating_summary();
                }
            }
            emit_partial_import(state, report, "the import was cancelled before the end");
        }
        Ok(Ok(Some(report))) => {
            let ratings_imported = report.ratings_imported;
            state.clear_tree_cache();
            state.clear_deletion_marks_of_stored_conversations().await;
            let mut summary_text = report.summary();
            let summary = import_summary(report);
            if let Some(details) = summary.details() {
                summary_text.push('\n');
                summary_text.push_str(&details);
            }
            if !state.shutdown.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
                if ratings_imported > 0 {
                    state.dispatch_rating_summary();
                }
            }
            state.emit(CoreEvent::ImportCompleted { summary });
            state.notify(NotificationLevel::Success, "Import Complete", summary_text);
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            // Large imports are saved in batches or one conversation at a time, so
            // earlier ones can be stored already.
            state.clear_tree_cache();
            state.clear_deletion_marks_of_stored_conversations().await;
            let ratings_imported = match &err {
                shale_store::StoreError::ImportInterrupted { report, .. } => {
                    report.ratings_imported
                }
                _ => 0,
            };
            if !state.shutdown.is_cancelled() {
                state.emit_conversations_loaded().await;
                state.emit_cost_summary().await;
                if ratings_imported > 0 {
                    state.dispatch_rating_summary();
                }
            }
            let message = err.to_string();
            if let shale_store::StoreError::ImportInterrupted { source, report } = err {
                emit_partial_import(
                    state,
                    *report,
                    &format!("the import stopped early: {source}"),
                );
            }
            state.notify(NotificationLevel::Error, "Import Failed", message);
        }
        Err(err) => tracing::error!(error = %err, "import_auto task panicked"),
    }
}

fn import_summary(report: shale_store::UniversalImportReport) -> ImportSummary {
    ImportSummary {
        format: report.format.display_name().to_owned(),
        conversations_imported: report.conversations_imported,
        messages_imported: report.messages_imported,
        merged_conversations: report.merged_conversations,
        messages_merged: report.messages_merged,
        skipped: report.skipped,
        warnings: report.warnings,
    }
}

/// Shows what an import saved before it ended early.
///
/// The next run skips the conversations that are saved, so this is the only time their
/// warnings can be shown.
fn emit_partial_import(
    state: &Arc<EngineState>,
    report: shale_store::UniversalImportReport,
    reason: &str,
) {
    let mut summary = import_summary(report);
    summary.warnings.insert(0, reason.to_owned());
    state.emit(CoreEvent::ImportCompleted { summary });
}

/// Imports `app`'s config from its default location, resolved through the `env` lookup.
pub(super) async fn handle_import_default_external_config(
    state: &Arc<EngineState>,
    app: ExternalAppKind,
    env: impl Fn(&str) -> Option<OsString>,
) {
    // Flatpak points `XDG_CONFIG_HOME` at Shale's own folder and keeps the user's value here.
    let env = |name: &str| match name {
        "XDG_CONFIG_HOME" if state.config.flatpak_sandbox => env("HOST_XDG_CONFIG_HOME"),
        _ => env(name),
    };
    let Some(path) = external_config_path_from_env(app, current_target_platform(), env) else {
        state.notify(
            NotificationLevel::Warning,
            "Home directory unavailable",
            "Could not locate your home directory. Enter the config file path manually below.",
        );
        return;
    };
    handle_import_external_config(state, path.to_string_lossy().into_owned(), None).await;
}

/// Longest quote of one warning or name in the notification of an import.
const MAX_IMPORT_LINE_CHARS: usize = 1_000;

/// Longest text of a failed import, which can quote several entries of the file.
const MAX_IMPORT_ERROR_CHARS: usize = 6_000;

fn cut_import_text(text: &str, max_chars: usize) -> String {
    let mut cut: String = text.chars().take(max_chars).collect();
    if text.chars().nth(max_chars).is_some() {
        cut.push('\u{2026}');
    }
    cut
}

/// Names the servers that got another id. Bounded like [`append_import_warnings`].
fn renamed_servers_text(renamed: &[(String, String)]) -> String {
    const MAX_NAMED: usize = 8;

    let mut text = renamed
        .iter()
        .take(MAX_NAMED)
        .map(|(requested, assigned)| {
            let name = |id: &str| cut_import_text(id, MAX_IMPORT_LINE_CHARS / 2);
            format!("`{}` as `{}`", name(requested), name(assigned))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if renamed.len() > MAX_NAMED {
        text.push_str(&format!(" and {} more", renamed.len() - MAX_NAMED));
    }
    text
}

/// Adds one line per warning. Bounded, so that a large config cannot make the notification
/// taller than the window. The log has all of them.
fn append_import_warnings(message: &mut String, warnings: &[String]) {
    const MAX_LINES: usize = 8;

    for warning in warnings.iter().take(MAX_LINES) {
        message.push('\n');
        message.push_str(&cut_import_text(warning, MAX_IMPORT_LINE_CHARS));
    }
    if warnings.len() > MAX_LINES {
        let hidden = warnings.len() - MAX_LINES;
        message.push_str(&format!("\nand {hidden} more, listed in the log"));
    }
}

/// What an external config import has written, and what the user needs to know about it.
#[derive(Default)]
struct StoredExternalConfig {
    added_servers: Vec<McpServerConfig>,
    /// `(requested id, assigned id)` for servers whose id was already taken.
    renamed_servers: Vec<(String, String)>,
    /// Servers that were already configured identically.
    unchanged_servers: usize,
    providers_imported: usize,
    /// Name servers, providers and keys, but never contain a secret value.
    warnings: Vec<String>,
    /// Keychain accounts of the imported provider keys.
    key_accounts: Vec<String>,
    /// Imported (or confirmed present) provider secrets for request snapshot scrubbing.
    imported_provider_secrets: Vec<(String, SecretKey)>,
}

impl StoredExternalConfig {
    /// Returns `true` if an imported secret is held in memory only. Ask after the
    /// whole import: a keyring created for a later secret also saves earlier ones.
    fn has_session_only_secrets(&self, store: &Store, secrets: &dyn SecretStore) -> bool {
        self.added_servers.iter().any(|server| {
            store
                .mcp_server_has_session_only_secret(&server.id)
                .unwrap_or_default()
        }) || self
            .key_accounts
            .iter()
            .any(|account| secrets.is_session_only(account))
    }
}

/// What an import can tell about the key in one keychain account.
enum StoredKey {
    Missing,
    Present(SecretKey),
    /// There may be a key, for this reason it cannot be read.
    Unreadable(String),
}

fn read_stored_key(secrets: &dyn SecretStore, account: &str) -> StoredKey {
    // Without the OS keychain, a key saved earlier looks absent, and a new one would replace
    // it as soon as the keychain answers. A transaction is offered only in that state. It is
    // checked first, because the store can move to the keychain between the two calls.
    let keychain_is_hidden = secrets.begin_transaction().is_some();
    match secrets.get(account) {
        Ok(Some(key)) if !key.is_empty() => StoredKey::Present(key),
        Ok(_) if keychain_is_hidden => {
            StoredKey::Unreadable("the OS keychain is not available".to_owned())
        }
        Ok(_) => StoredKey::Missing,
        Err(err) => StoredKey::Unreadable(err.to_string()),
    }
}

/// Finds the provider that an imported entry for the address of `config` belongs to.
///
/// The current address of each provider counts, not the one it was imported with, because
/// its key is sent there. A provider that shares its key with one at another address is no
/// match, since a key saved for it would also go to that other address.
fn find_provider_at_same_address<'a>(
    existing: &'a [ProviderConfig],
    config: &ProviderConfig,
) -> Option<&'a ProviderConfig> {
    let shares_key_with_other_address = |provider: &ProviderConfig| {
        existing.iter().any(|other| {
            other.keychain_account == provider.keychain_account
                && !other.base_url.trim().is_empty()
                && !is_same_endpoint(&other.base_url, &provider.base_url)
        })
    };
    let matches: Vec<&ProviderConfig> = existing
        .iter()
        .filter(|provider| {
            provider.kind == config.kind
                && is_same_endpoint(&provider.base_url, &config.base_url)
                && !shares_key_with_other_address(provider)
        })
        .collect();
    matches
        .iter()
        .find(|provider| provider.keychain_account == config.keychain_account)
        .or(matches.first())
        .copied()
}

/// Imports one provider entry. A provider in `existing` with the same address is used as it
/// is; otherwise a new one is added, with a key slot that holds no key yet.
///
/// A key is only ever added, never replaced: the file may be older than what the user typed,
/// and a lost key cannot be recovered. Problems with a key are added to `warnings`, and the
/// provider is still imported. `reported_accounts` keeps the accounts already reported,
/// because the models of one provider share a key.
fn import_provider_model(
    store: &Store,
    secrets: &dyn SecretStore,
    existing: &mut Vec<ProviderConfig>,
    model: &ImportedProviderModel,
    reported_accounts: &mut Vec<String>,
    stored: &mut StoredExternalConfig,
) -> shale_store::StoreResult<()> {
    let mut config = model
        .to_provider_config()
        .ok_or_else(|| shale_store::StoreError::Import("it has no base URL".to_owned()))?;
    let api_key = model.api_key.as_ref().filter(|key| !key.is_empty());

    let stored_key = if let Some(provider) = find_provider_at_same_address(existing, &config) {
        config = provider.clone();
        read_stored_key(secrets, &config.keychain_account)
    } else {
        // A key in the usual slot belongs to another address if a provider there uses it. If
        // none does, it is left over from a removed one whose address is no longer known.
        let usual_slot_is_free = !existing
            .iter()
            .any(|provider| provider.keychain_account == config.keychain_account)
            && matches!(
                read_stored_key(secrets, &config.keychain_account),
                StoredKey::Missing
            );
        if !usual_slot_is_free {
            // The importer already asks for a key if the entry has its own address.
            if api_key.is_none()
                && config.kind.requires_api_key()
                && !is_endpoint_keychain_account(&config.keychain_account)
            {
                stored.warnings.push(format!(
                    "Model `{}`: imported without an API key, because the stored key may belong to another base URL; enter one in Shale settings",
                    model.title
                ));
            }
            config.keychain_account = own_endpoint_keychain_account(config.kind, config.id);
        }
        store.upsert_provider_config(&config)?;
        existing.push(config.clone());
        StoredKey::Missing
    };

    let Some(api_key) = api_key else {
        return Ok(());
    };
    let problem = match stored_key {
        StoredKey::Missing => match secrets.set(&config.keychain_account, api_key) {
            Ok(()) => {
                stored.key_accounts.push(config.keychain_account.clone());
                stored
                    .imported_provider_secrets
                    .push((config.keychain_account.clone(), api_key.clone()));
                None
            }
            Err(err) => Some(format!(
                "Model `{}`: its API key could not be saved ({err}); enter it in Shale settings",
                model.title
            )),
        },
        StoredKey::Present(key) if key.expose().trim() == api_key.expose() => {
            stored
                .imported_provider_secrets
                .push((config.keychain_account.clone(), key));
            None
        }
        StoredKey::Present(key) => {
            stored
                .imported_provider_secrets
                .push((config.keychain_account.clone(), key));
            Some(format!(
                "Provider `{}`: kept the API key stored in Shale; the file has a different one for `{}`, enter it in Shale settings if you want to use it",
                config.display_name, model.title
            ))
        }
        StoredKey::Unreadable(reason) => Some(format!(
            "Provider `{}`: the API key for `{}` was not saved, because Shale cannot check whether one is stored already ({reason}); enter it in Shale settings if you want to use it",
            config.display_name, model.title
        )),
    };
    if let Some(problem) = problem
        && !reported_accounts.contains(&config.keychain_account)
    {
        stored.warnings.push(problem);
        reported_accounts.push(config.keychain_account);
    }
    Ok(())
}

/// Writes an imported config to the stores. Each entry commits on its own, and one that
/// cannot be stored becomes a warning, so that it does not stop the others.
fn store_external_config(
    store: &Store,
    secrets: &dyn SecretStore,
    imported: ExternalConfigImport,
) -> StoredExternalConfig {
    let mut stored = StoredExternalConfig {
        warnings: imported.warnings,
        ..StoredExternalConfig::default()
    };
    for srv in imported.mcp_servers {
        // Secrets are merged back in transiently, ONLY to hand them to
        // `Store::import_mcp_server`, which writes them exclusively into
        // `SecretStore` and strips every secret from SQLite `transport_json`.
        let full_cfg = srv.to_mcp_server_config_with_secrets();
        match store.import_mcp_server(&full_cfg, &srv.unset_names) {
            Ok(McpServerImport::Added(added)) => {
                if added.id != full_cfg.id {
                    stored.renamed_servers.push((full_cfg.id, added.id.clone()));
                }
                stored.added_servers.push(added);
            }
            Ok(McpServerImport::AlreadyPresent(_)) => stored.unchanged_servers += 1,
            Err(err) => stored.warnings.push(format!(
                "MCP server `{}` was not imported: {err}",
                full_cfg.name
            )),
        }
    }

    if imported.provider_models.is_empty() {
        return stored;
    }
    let mut existing = match store.list_provider_configs() {
        Ok(existing) => existing,
        Err(err) => {
            stored
                .warnings
                .push(format!("No provider was imported: {err}"));
            return stored;
        }
    };
    let mut reported_accounts = Vec::new();
    for model in &imported.provider_models {
        match import_provider_model(
            store,
            secrets,
            &mut existing,
            model,
            &mut reported_accounts,
            &mut stored,
        ) {
            Ok(()) => stored.providers_imported += 1,
            Err(err) => stored
                .warnings
                .push(format!("Model `{}` was not imported: {err}", model.title)),
        }
    }
    stored
}

pub(super) async fn handle_import_external_config(
    state: &Arc<EngineState>,
    source_path: String,
    expected_file: Option<FileIdentity>,
) {
    let store = Arc::clone(&state.store);
    let secrets = Arc::clone(&state.secrets);
    let path_hint = source_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        let path = PathBuf::from(&source_path);
        let (file, _) =
            shale_store::db::open_regular_file_nofollow(&path, expected_file.as_ref())?;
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
        let stored = store_external_config(&store, secrets.as_ref(), imported);
        let session_only = SessionOnly::check(secrets.as_ref(), || {
            stored.has_session_only_secrets(&store, secrets.as_ref())
        })
        .map(SessionOnly::notice);
        Ok::<_, shale_store::StoreError>((source_app, stored, session_only))
    })
    .await;
    state.refresh_session_only_keys();

    match res {
        Ok(Ok((source_app, stored, session_only))) => {
            let StoredExternalConfig {
                added_servers,
                renamed_servers,
                unchanged_servers,
                providers_imported,
                warnings,
                key_accounts: _,
                imported_provider_secrets,
            } = stored;
            for (account, secret) in imported_provider_secrets {
                state.remember_provider_secret(account, secret);
            }
            let mcp_servers_imported = added_servers.len();
            let servers_turned_off = added_servers.iter().filter(|srv| !srv.enabled).count();
            for srv in added_servers {
                // Drop grants left over from an earlier server with this id, so
                // the imported one always starts without "Always allow" tools.
                state.begin_always_allow_revocation(&srv.id);
                prune_saved_always_allow_for_server(state, &srv.id).await;
                state.mcp.upsert_server(srv).await;
            }
            if mcp_servers_imported > 0 {
                state.invalidate_mcp_snapshot_secrets();
                state.emit_mcp_snapshot();
            }
            if providers_imported > 0 {
                state.invalidate_provider_cache();
                state.invalidate_provider_snapshot_hydration();
                state.emit_providers_updated().await;
            }
            state.emit(CoreEvent::ExternalConfigImported {
                source_app: source_app.clone(),
                mcp_servers_imported,
                providers_imported,
            });
            for warning in &warnings {
                tracing::warn!(source_app = %source_app, warning = %warning, "external config import warning");
            }
            let mut message = format!(
                "Imported {} and {}.",
                shale_ui::theme::count_label(
                    mcp_servers_imported as u64,
                    "MCP server",
                    "MCP servers",
                ),
                shale_ui::theme::count_label(providers_imported as u64, "provider", "providers"),
            );
            if servers_turned_off > 0 {
                message.push_str(&format!(
                    " {} {} turned off; check what a server runs before you enable it in Settings.",
                    shale_ui::theme::count_label(
                        servers_turned_off as u64,
                        "added MCP server",
                        "added MCP servers",
                    ),
                    if servers_turned_off == 1 { "is" } else { "are" },
                ));
            }
            if unchanged_servers > 0 {
                message.push_str(&format!(
                    " {} {} already configured and left unchanged.",
                    shale_ui::theme::count_label(
                        unchanged_servers as u64,
                        "MCP server",
                        "MCP servers",
                    ),
                    if unchanged_servers == 1 {
                        "was"
                    } else {
                        "were"
                    },
                ));
            }
            if !renamed_servers.is_empty() {
                let renames = renamed_servers_text(&renamed_servers);
                message.push_str(&format!(
                    " Existing servers were not replaced; added {renames}. Imported servers do not reuse stored secrets or tool approvals."
                ));
            }
            if let Some(notice) = session_only {
                message.push(' ');
                message.push_str(notice);
            }
            append_import_warnings(&mut message, &warnings);
            let level =
                if warnings.is_empty() && renamed_servers.is_empty() && session_only.is_none() {
                    NotificationLevel::Success
                } else {
                    NotificationLevel::Warning
                };
            state.notify(level, format!("Imported {source_app} Config"), message);
        }
        Ok(Err(err)) => {
            state.invalidate_provider_cache();
            state.notify(
                NotificationLevel::Error,
                "External Config Import Failed",
                cut_import_text(&err.to_string(), MAX_IMPORT_ERROR_CHARS),
            );
        }
        Err(err) => {
            state.invalidate_provider_cache();
            tracing::error!(error = %err, "import_external_config task panicked");
        }
    }
}

/// Explains a `.txt` that Shale added to an extension it does not trust. Empty if it did not.
fn added_txt_note(requested: &str, saved: &str) -> &'static str {
    let is_added = saved
        .strip_suffix(".txt")
        .is_some_and(|original| original.contains('.'))
        && !requested.to_ascii_lowercase().ends_with(".txt");
    if is_added {
        ". Added .txt so that it cannot run by accident. Rename the file to use it."
    } else {
        ""
    }
}

pub(super) fn dispatch_export_artifact(
    state: &Arc<EngineState>,
    filename: String,
    content: String,
) {
    let s = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let flatpak_sandbox = state.config.flatpak_sandbox;
    let safe_name =
        shale_core::sanitize_artifact_filename(&filename, None, shale_core::ArtifactKind::Code);
    let note = added_txt_note(&filename, &safe_name);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // Include the content: a repeated click is a duplicate, but another artifact with the
    // same name is not, and it gets its own numbered file.
    std::hash::Hash::hash(&(&safe_name, &content), &mut hasher);
    let task_key =
        super::scheduler::BackgroundTaskKey::ExportArtifact(std::hash::Hasher::finish(&hasher));
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let res = tokio::task::spawn_blocking(move || {
            if flatpak_sandbox {
                return Err(sandbox_refusal(
                    "the Flatpak version of Shale cannot reach your Downloads folder. Click Copy and paste the text into a file",
                ));
            }
            let base = default_export_dir(export_dir_override.as_deref());
            let target = base.join(&safe_name);
            let written = write_generated_file(&target, "artifact", content.as_bytes(), true)?;
            Ok::<_, shale_store::StoreError>((target, written))
        })
        .await;
        match res {
            Ok(Ok((requested, written))) => {
                s.notify(
                    NotificationLevel::Success,
                    "Artifact Saved",
                    format!(
                        "Saved artifact to {}{}{note}",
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

/// Writes the daily usage of `period` as CSV. The file lists where the money went, so it is
/// written with owner-only permissions like every other export.
pub(super) fn dispatch_export_usage_csv(state: &Arc<EngineState>, period: CostPeriod) {
    let s = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let flatpak_sandbox = state.config.flatpak_sandbox;
    let task_key = super::scheduler::BackgroundTaskKey::ExportUsageCsv(period);
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let store = Arc::clone(&s.store);
        let res = tokio::task::spawn_blocking(move || {
            if flatpak_sandbox {
                return Err(sandbox_refusal(
                    "the Flatpak version of Shale cannot reach your Downloads folder",
                ));
            }
            let now = Utc::now();
            let rows = store.daily_usage(period.since(now), local_offset_at)?;
            if rows.is_empty() {
                return Ok(None);
            }
            let name = usage_csv_file_name(period, local_day_of(now));
            let target = default_export_dir(export_dir_override.as_deref()).join(name);
            let written =
                write_generated_file(&target, "shale-usage", usage_csv(&rows).as_bytes(), false)?;
            Ok::<_, shale_store::StoreError>(Some((target, written)))
        })
        .await;
        match res {
            Ok(Ok(Some((requested, written)))) => s.notify(
                NotificationLevel::Success,
                "Usage Exported",
                format!(
                    "Saved usage to {}{}",
                    written.display(),
                    kept_existing_note(&requested, &written)
                ),
            ),
            Ok(Ok(None)) => s.notify(
                NotificationLevel::Info,
                "No Usage to Export",
                "There is no recorded usage in this period.",
            ),
            Ok(Err(err)) => s.notify(
                NotificationLevel::Error,
                "Usage Export Failed",
                format!("Could not save the CSV file: {err}"),
            ),
            Err(err) => s.notify(
                NotificationLevel::Error,
                "Usage Export Failed",
                format!("The export task failed: {err}"),
            ),
        }
    }) {
        tracing::debug!(?period, "deduplicated in-flight ExportUsageCsv request");
    }
}

/// Writes a generated image to the export folder without replacing an existing file.
pub(super) fn dispatch_save_image(state: &Arc<EngineState>, attachment: Box<Attachment>) {
    let s = Arc::clone(state);
    let export_dir_override = state.config.export_dir_override.clone();
    let flatpak_sandbox = state.config.flatpak_sandbox;
    let task_key = super::scheduler::BackgroundTaskKey::SaveImage(attachment.id);
    let store_for_blob = Arc::clone(&state.store);
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let res = tokio::task::spawn_blocking(move || {
            if flatpak_sandbox {
                return Err(
                    "the Flatpak version of Shale cannot reach your Downloads folder".to_owned(),
                );
            }
            let bytes = if attachment.kind != shale_core::AttachmentKind::Image {
                None
            } else if let Some(data) = attachment.data_base64.as_deref() {
                shale_core::decode_base64(data)
            } else if let Some(sha256) = attachment.blob_sha256.as_deref() {
                store_for_blob
                    .get_attachment_blob(sha256)
                    .map_err(|err| err.to_string())?
                    .map(|(_mime, raw)| raw)
            } else {
                None
            }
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
            // The filter is made for text and would append `.txt` to an image extension.
            let safe_name = shale_core::sanitize_artifact_filename(
                &format!("{stem}.txt"),
                None,
                shale_core::ArtifactKind::Code,
            );
            let target = default_export_dir(export_dir_override.as_deref())
                .join(safe_name)
                .with_extension(extension);
            // Providers reuse names such as `generated-1.png`, so an earlier image with the
            // same name must be kept.
            write_generated_file(&target, "image", &bytes, true).map_err(|err| err.to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_list_of_renamed_servers_is_cut() {
        let renamed = |count: usize, id: &str| {
            let ids: Vec<_> = (0..count)
                .map(|n| (format!("{id}{n}"), format!("{id}{n}-2")))
                .collect();
            renamed_servers_text(&ids)
        };
        assert_eq!(renamed(2, "s"), "`s0` as `s0-2`, `s1` as `s1-2`");
        let text = renamed(11, "s");
        assert!(text.ends_with("`s7` as `s7-2` and 3 more"), "{text}");
        assert!(renamed(100, &"x".repeat(50_000)).chars().count() < 9_000);
    }
}
