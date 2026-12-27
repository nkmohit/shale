//! Backup, restore, explicit manual compaction, and attachment-blob maintenance
//! of the local SQLite database.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shale_core::{
    AttachmentBlobMaintenanceSummary, CoreEvent, DatabaseCompactionResult,
    DatabaseMaintenanceStatus, NotificationLevel,
};
use shale_store::{
    CompactionOutcome, IntegrityCheckCancel, StoreResult, cancel_pending_restore, compact_database,
    prepare_restore,
};

use super::EngineState;
use super::import_export::{default_export_dir, sandbox_refusal};
use super::scheduler::{BackgroundTaskCancel, BackgroundTaskKey, BackgroundTaskRelease};

pub(super) async fn handle_backup_database(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    let name = format!(
        "shale-backup-{}.db",
        chrono::Local::now().format("%Y-%m-%d-%H%M%S")
    );
    let destination = default_export_dir(state.config.export_dir_override.as_deref()).join(name);
    let flatpak_sandbox = state.config.flatpak_sandbox;
    let result = tokio::task::spawn_blocking(move || {
        if flatpak_sandbox {
            return Err(sandbox_refusal(
                "the Flatpak version of Shale cannot reach your Downloads folder",
            ));
        }
        store.backup_to_path(&destination)
    })
    .await;
    match result {
        Ok(Ok(report)) => state.notify(
            NotificationLevel::Success,
            "Backup Complete",
            format!(
                "Saved to {}. It holds all your chats without encryption, so keep it in a safe place.",
                report.destination.display()
            ),
        ),
        Ok(Err(err)) => state.notify(NotificationLevel::Error, "Backup Failed", err.to_string()),
        Err(err) => tracing::error!(error = %err, "backup task panicked"),
    }
}

pub(super) async fn handle_prepare_database_restore(state: &Arc<EngineState>, source: String) {
    let source = PathBuf::from(source);
    let Some(result) = with_database_path(state, move |db| prepare_restore(&source, db)).await
    else {
        return;
    };
    match result {
        Ok(()) => {
            state.emit(CoreEvent::DatabaseRestoreChanged { prepared: true });
            state.notify(
                NotificationLevel::Success,
                "Backup Checked",
                "Quit Shale and start it again to restore the backup.",
            );
        }
        Err(err) => state.notify(NotificationLevel::Error, "Restore Failed", err.to_string()),
    }
}

pub(super) async fn handle_cancel_database_restore(state: &Arc<EngineState>) {
    let Some(result) = with_database_path(state, cancel_pending_restore).await else {
        return;
    };
    match result {
        Ok(_) => {
            state.emit(CoreEvent::DatabaseRestoreChanged { prepared: false });
            state.notify(
                NotificationLevel::Info,
                "Restore Cancelled",
                "Your chats stay as they are.",
            );
        }
        Err(err) => state.notify(
            NotificationLevel::Error,
            "Could Not Cancel Restore",
            err.to_string(),
        ),
    }
}

/// Reads current compaction/freelist status from SQLite off the async worker pool
/// and emits [`CoreEvent::DatabaseMaintenanceStatusUpdated`].
pub(super) async fn emit_database_maintenance_status(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    let compaction_in_progress =
        state.is_background_task_running(BackgroundTaskKey::CompactDatabase);
    let attachment_gc_in_progress =
        state.is_background_task_running(BackgroundTaskKey::AttachmentBlobMaintenance);
    let result = tokio::task::spawn_blocking(move || store.compaction_status()).await;
    match result {
        Ok(Ok(status)) => {
            if state.shutdown.is_cancelled() {
                return;
            }
            state.emit(CoreEvent::DatabaseMaintenanceStatusUpdated {
                status: DatabaseMaintenanceStatus {
                    database_bytes: status.database_bytes,
                    free_bytes: status.free_bytes,
                    legacy_compaction_needed: status.legacy_compaction_needed,
                    exceeds_auto_compaction_limit: status.exceeds_auto_compaction_limit,
                    required_db_volume_bytes: status.required_db_volume_bytes,
                    required_temp_volume_bytes: status.required_temp_volume_bytes,
                    compaction_in_progress,
                    attachment_gc_in_progress,
                },
            });
        }
        Ok(Err(err)) => {
            tracing::debug!(error = %err, "could not read database compaction status");
        }
        Err(err) => tracing::error!(error = %err, "database compaction status task panicked"),
    }
}

/// Runs explicit manual compaction (including legacy databases exceeding 256 MiB)
/// with free-space verification and cooperative cancellation.
pub(super) async fn handle_compact_database(
    state: &Arc<EngineState>,
    cancel: BackgroundTaskCancel,
    release: BackgroundTaskRelease,
) {
    emit_database_maintenance_status(state).await;

    let db_cancel = IntegrityCheckCancel::new();
    let watcher_cancel = db_cancel.clone();
    let watcher_bg_cancel = cancel.clone();
    let cancel_watcher = tokio::spawn(async move {
        watcher_bg_cancel.cancelled().await;
        watcher_cancel.cancel();
    });

    let store = Arc::clone(&state.store);
    let blocking_cancel = db_cancel.clone();
    let task_result =
        tokio::task::spawn_blocking(move || compact_database(&store, &blocking_cancel)).await;
    cancel_watcher.abort();

    // Release the task slot before emitting the completion event and status refresh so
    // the user can immediately retry without colliding with the finishing task guard.
    release.release();

    if state.shutdown.is_cancelled() {
        return;
    }

    let outcome = match task_result {
        Ok(Ok(report)) => match report.outcome {
            CompactionOutcome::Completed => {
                state.notify(
                    NotificationLevel::Success,
                    "Database Compacted",
                    format!(
                        "Compacted database from {} to {} and enabled automatic space reclamation.",
                        format_human_bytes(report.file_bytes_before),
                        format_human_bytes(report.file_bytes_after),
                    ),
                );
                DatabaseCompactionResult::Completed {
                    bytes_before: report.file_bytes_before,
                    bytes_after: report.file_bytes_after,
                    wal_truncated: report.wal_truncated,
                }
            }
            CompactionOutcome::NotNeeded => {
                state.notify(
                    NotificationLevel::Info,
                    "Database Already Up to Date",
                    if report.released_pages > 0 {
                        format!(
                            "Automatic space reclamation is already active; reclaimed {} free pages.",
                            report.released_pages
                        )
                    } else {
                        "Automatic space reclamation is already active; no full compaction is needed."
                            .to_owned()
                    },
                );
                DatabaseCompactionResult::NotNeeded {
                    released_pages: report.released_pages,
                    bytes_before: report.file_bytes_before,
                    bytes_after: report.file_bytes_after,
                }
            }
            CompactionOutcome::InsufficientSpace => {
                let (required_bytes, available_bytes) = report
                    .insufficient_space
                    .as_ref()
                    .map_or((0, None), |req| (req.required_bytes, req.available_bytes));
                let detail = match available_bytes {
                    Some(avail) => format!(
                        "Needs about {} of free disk space, but only {} is available.",
                        format_human_bytes(required_bytes),
                        format_human_bytes(avail),
                    ),
                    None => format!(
                        "Needs about {} of free disk space, and available space could not be checked.",
                        format_human_bytes(required_bytes),
                    ),
                };
                state.notify(NotificationLevel::Warning, "Not Enough Free Space", detail);
                DatabaseCompactionResult::InsufficientSpace {
                    required_bytes,
                    available_bytes,
                }
            }
            CompactionOutcome::Interrupted => {
                state.notify(
                    NotificationLevel::Info,
                    "Compaction Cancelled",
                    "Database compaction was cancelled. Your database was left unchanged.",
                );
                DatabaseCompactionResult::Cancelled
            }
            CompactionOutcome::TooLarge => {
                let reason = "Database exceeded compaction size limit.".to_owned();
                state.notify(
                    NotificationLevel::Error,
                    "Compaction Failed",
                    reason.clone(),
                );
                DatabaseCompactionResult::Failed { reason }
            }
        },
        Ok(Err(err)) => {
            let reason = err.to_string();
            state.notify(
                NotificationLevel::Error,
                "Compaction Failed",
                reason.clone(),
            );
            DatabaseCompactionResult::Failed { reason }
        }
        Err(err) => {
            tracing::error!(error = %err, "database compaction task panicked");
            let reason = "Database compaction failed unexpectedly.".to_owned();
            state.notify(
                NotificationLevel::Error,
                "Compaction Failed",
                reason.clone(),
            );
            DatabaseCompactionResult::Failed { reason }
        }
    };

    state.emit(CoreEvent::DatabaseCompactionFinished { result: outcome });
    emit_database_maintenance_status(state).await;
}

/// Runs a non-destructive attachment-blob audit, link rebuild, and orphan GC pass
/// without running full salvage.
pub(super) async fn handle_attachment_blob_gc(
    state: &Arc<EngineState>,
    release: BackgroundTaskRelease,
) {
    emit_database_maintenance_status(state).await;

    let store = Arc::clone(&state.store);
    let task_result = tokio::task::spawn_blocking(move || store.gc_attachment_blobs()).await;
    release.release();

    if state.shutdown.is_cancelled() {
        return;
    }

    match task_result {
        Ok(Ok(report)) => {
            let summary = AttachmentBlobMaintenanceSummary {
                total_blobs: report.audit.total_blobs,
                total_blob_bytes: report.audit.total_blob_bytes,
                dangling_blob_refs: report.audit.dangling_blob_refs,
                messages_with_dangling_refs: report.audit.messages_with_dangling_refs,
                unreadable_messages: report.audit.unreadable_messages,
                links_rebuilt: report.links_rebuilt,
                stale_links_removed: report.stale_links_removed,
                orphaned_blobs_deleted: report.orphaned_blobs_deleted,
                reclaimed_bytes: report.reclaimed_bytes,
            };
            let level = if summary.dangling_blob_refs > 0 || summary.unreadable_messages > 0 {
                NotificationLevel::Warning
            } else if summary.orphaned_blobs_deleted > 0
                || summary.links_rebuilt > 0
                || summary.stale_links_removed > 0
            {
                NotificationLevel::Success
            } else {
                NotificationLevel::Info
            };
            let message = if summary.orphaned_blobs_deleted == 0
                && summary.links_rebuilt == 0
                && summary.stale_links_removed == 0
                && summary.dangling_blob_refs == 0
                && summary.unreadable_messages == 0
            {
                "All attachment blobs and reference links are consistent.".to_owned()
            } else {
                format!(
                    "Removed {} unreferenced blobs ({}), rebuilt {} links, removed {} stale links{}.",
                    summary.orphaned_blobs_deleted,
                    format_human_bytes(summary.reclaimed_bytes),
                    summary.links_rebuilt,
                    summary.stale_links_removed,
                    if summary.dangling_blob_refs > 0 {
                        format!(
                            ", and detected {} dangling references (left untouched)",
                            summary.dangling_blob_refs
                        )
                    } else {
                        String::new()
                    },
                )
            };
            state.notify(level, "Attachment Storage Checked", message);
            state.emit(CoreEvent::AttachmentBlobGcFinished { summary });
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Attachment Check Failed",
                err.to_string(),
            );
        }
        Err(err) => tracing::error!(error = %err, "attachment blob GC task panicked"),
    }

    emit_database_maintenance_status(state).await;
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Runs `work` with the path of the open database on a blocking thread. `work` must not
/// open that file: closing it would drop the locks of the running [`shale_store::Store`].
async fn with_database_path<T: Send + 'static>(
    state: &Arc<EngineState>,
    work: impl FnOnce(&Path) -> StoreResult<T> + Send + 'static,
) -> Option<StoreResult<T>> {
    let Some(path) = state.store.path().map(Path::to_path_buf) else {
        state.notify(
            NotificationLevel::Error,
            "Restore Failed",
            "This session keeps its chats in memory only, so there is no database to replace.",
        );
        return None;
    };
    match tokio::task::spawn_blocking(move || work(&path)).await {
        Ok(result) => Some(result),
        Err(err) => {
            tracing::error!(error = %err, "restore task panicked");
            None
        }
    }
}
