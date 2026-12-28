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
///
/// Serialized under `state.database_maintenance_emit` and checks running background
/// task flags **after** `spawn_blocking` completes so a concurrent refresh cannot
/// emit a stale `*_in_progress = true` after compaction or GC finishes.
pub(super) async fn emit_database_maintenance_status(state: &Arc<EngineState>) {
    emit_database_maintenance_status_with(state, |store| store.compaction_status()).await;
}

async fn emit_database_maintenance_status_with<F>(state: &Arc<EngineState>, read_status: F)
where
    F: FnOnce(Arc<shale_store::Store>) -> StoreResult<shale_store::DatabaseCompactionStatus>
        + Send
        + 'static,
{
    let _emit_order = state.database_maintenance_emit.lock().await;
    emit_database_maintenance_status_locked_with(state, read_status).await;
}

async fn emit_database_maintenance_status_locked_with<F>(state: &Arc<EngineState>, read_status: F)
where
    F: FnOnce(Arc<shale_store::Store>) -> StoreResult<shale_store::DatabaseCompactionStatus>
        + Send
        + 'static,
{
    if state.shutdown.is_cancelled() {
        return;
    }
    let store = Arc::clone(&state.store);
    let result = tokio::task::spawn_blocking(move || read_status(store)).await;
    if state.shutdown.is_cancelled() {
        return;
    }
    match result {
        Ok(Ok(status)) => {
            let compaction_in_progress =
                state.is_background_task_running(BackgroundTaskKey::CompactDatabase);
            let attachment_gc_in_progress =
                state.is_background_task_running(BackgroundTaskKey::AttachmentBlobMaintenance);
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
        Err(err) => {
            tracing::error!(error = %err, "database compaction status task panicked");
        }
    }
}

/// Runs explicit manual compaction (including legacy databases exceeding 256 MiB)
/// with free-space verification and cooperative cancellation.
pub(super) async fn handle_compact_database(
    state: &Arc<EngineState>,
    cancel: BackgroundTaskCancel,
    release: BackgroundTaskRelease,
) {
    handle_compact_database_with(
        state,
        cancel,
        release,
        |store, db_cancel| compact_database(&store, &db_cancel),
        |store| store.compaction_status(),
    )
    .await;
}

async fn handle_compact_database_with<RunCompact, ReadStatus>(
    state: &Arc<EngineState>,
    cancel: BackgroundTaskCancel,
    release: BackgroundTaskRelease,
    run_compact: RunCompact,
    read_status: ReadStatus,
) where
    RunCompact: FnOnce(
            Arc<shale_store::Store>,
            IntegrityCheckCancel,
        ) -> StoreResult<shale_store::ManualCompactionReport>
        + Send
        + 'static,
    ReadStatus: Fn(Arc<shale_store::Store>) -> StoreResult<shale_store::DatabaseCompactionStatus>
        + Send
        + Sync
        + 'static,
{
    let read_status = Arc::new(read_status);
    {
        let read_initial = Arc::clone(&read_status);
        emit_database_maintenance_status_with(state, move |store| read_initial(store)).await;
    }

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
        tokio::task::spawn_blocking(move || run_compact(store, blocking_cancel)).await;
    cancel_watcher.abort();

    // Serialize slot release, terminal completion event, and post-operation status
    // refresh so no concurrent status refresh can emit a stale `*_in_progress = true` last.
    let _emit_order = state.database_maintenance_emit.lock().await;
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
    emit_database_maintenance_status_locked_with(state, move |store| read_status(store)).await;
}

/// Runs a non-destructive attachment-blob audit, link rebuild, and orphan GC pass
/// without running full salvage.
pub(super) async fn handle_attachment_blob_gc(
    state: &Arc<EngineState>,
    release: BackgroundTaskRelease,
) {
    handle_attachment_blob_gc_with(
        state,
        release,
        |store| store.gc_attachment_blobs(),
        |store| store.compaction_status(),
    )
    .await;
}

async fn handle_attachment_blob_gc_with<RunGc, ReadStatus>(
    state: &Arc<EngineState>,
    release: BackgroundTaskRelease,
    run_gc: RunGc,
    read_status: ReadStatus,
) where
    RunGc: FnOnce(Arc<shale_store::Store>) -> StoreResult<shale_store::AttachmentBlobGcReport>
        + Send
        + 'static,
    ReadStatus: Fn(Arc<shale_store::Store>) -> StoreResult<shale_store::DatabaseCompactionStatus>
        + Send
        + Sync
        + 'static,
{
    let read_status = Arc::new(read_status);
    {
        let read_initial = Arc::clone(&read_status);
        emit_database_maintenance_status_with(state, move |store| read_initial(store)).await;
    }

    let store = Arc::clone(&state.store);
    let task_result = tokio::task::spawn_blocking(move || run_gc(store)).await;

    // Serialize slot release, terminal event, and post-operation status refresh so
    // `attachment_gc_in_progress` is always cleared even on DB errors or panics.
    let _emit_order = state.database_maintenance_emit.lock().await;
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
            let message = format_attachment_gc_toast_message(&summary);
            state.notify(level, "Attachment Storage Checked", message);
            state.emit(CoreEvent::AttachmentBlobGcFinished { summary });
        }
        Ok(Err(err)) => {
            let reason = err.to_string();
            state.notify(
                NotificationLevel::Error,
                "Attachment Check Failed",
                reason.clone(),
            );
            state.emit(CoreEvent::AttachmentBlobGcFailed { reason });
        }
        Err(err) => {
            tracing::error!(error = %err, "attachment blob GC task panicked");
            let reason = "Attachment blob maintenance failed unexpectedly.".to_owned();
            state.notify(
                NotificationLevel::Error,
                "Attachment Check Failed",
                reason.clone(),
            );
            state.emit(CoreEvent::AttachmentBlobGcFailed { reason });
        }
    }

    emit_database_maintenance_status_locked_with(state, move |store| read_status(store)).await;
}

fn format_attachment_gc_toast_message(summary: &AttachmentBlobMaintenanceSummary) -> String {
    if summary.orphaned_blobs_deleted == 0
        && summary.links_rebuilt == 0
        && summary.stale_links_removed == 0
        && summary.dangling_blob_refs == 0
        && summary.unreadable_messages == 0
    {
        return "All attachment blobs and reference links are consistent.".to_owned();
    }

    let mut parts = vec![format!(
        "Removed {} unreferenced blobs ({}), rebuilt {} links, removed {} stale links",
        summary.orphaned_blobs_deleted,
        format_human_bytes(summary.reclaimed_bytes),
        summary.links_rebuilt,
        summary.stale_links_removed,
    )];
    if summary.dangling_blob_refs > 0 {
        parts.push(format!(
            "detected {} dangling references (left untouched)",
            summary.dangling_blob_refs
        ));
    }
    if summary.unreadable_messages > 0 {
        parts.push(format!(
            "preserved {} unreadable message attachment rows",
            summary.unreadable_messages
        ));
    }
    let mut message = parts.join(", ");
    message.push('.');
    message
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

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::time::Duration;

    use shale_store::{DatabaseCompactionStatus, ManualCompactionReport, StoreError};

    use super::*;

    fn drain_events(rx: &mut crate::event_channel::CoreEventReceiver) -> Vec<CoreEvent> {
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        events
    }

    #[tokio::test]
    async fn concurrent_status_refresh_does_not_emit_stale_in_progress_after_completion() {
        let (state, mut event_rx, _notice_rx) = super::super::tests::test_engine_state_with_config(
            super::super::EngineConfig::default(),
        );

        // Case 1: A concurrent status refresh starts while compaction is active and
        // completes while compaction finishes. Serialization under `database_maintenance_emit`
        // guarantees the final status reflects the completed state with `in_progress = false`.
        let compact_entered = Arc::new(Barrier::new(2));
        let allow_compact_finish = Arc::new(Barrier::new(2));
        let status_in_blocking = Arc::new(Barrier::new(2));
        let release_status_read = Arc::new(Barrier::new(2));
        let (compact_done_tx, compact_done_rx) = tokio::sync::oneshot::channel();

        let compact_state = Arc::clone(&state);
        let compact_entered_tx = Arc::clone(&compact_entered);
        let allow_compact_rx = Arc::clone(&allow_compact_finish);
        assert!(state.try_spawn_background_task_with_release(
            BackgroundTaskKey::CompactDatabase,
            move |cancel, release| async move {
                handle_compact_database_with(
                    &compact_state,
                    cancel,
                    release,
                    move |_store, _db_cancel| {
                        compact_entered_tx.wait();
                        allow_compact_rx.wait();
                        Ok(ManualCompactionReport {
                            outcome: CompactionOutcome::NotNeeded,
                            ..ManualCompactionReport::default()
                        })
                    },
                    |_store| {
                        Ok(DatabaseCompactionStatus {
                            database_bytes: 4096,
                            ..DatabaseCompactionStatus::default()
                        })
                    },
                )
                .await;
                let _ = compact_done_tx.send(());
            },
        ));

        // Wait until compaction is running (after its initial status emission).
        tokio::task::spawn_blocking(move || compact_entered.wait())
            .await
            .expect("join compact enter barrier");

        // Start a concurrent status refresh while CompactDatabase is running.
        let refresh_state = Arc::clone(&state);
        let entered_clone = Arc::clone(&status_in_blocking);
        let release_clone = Arc::clone(&release_status_read);
        let concurrent_refresh = tokio::spawn(async move {
            emit_database_maintenance_status_with(&refresh_state, move |_store| {
                entered_clone.wait();
                release_clone.wait();
                Ok(DatabaseCompactionStatus {
                    database_bytes: 4096,
                    legacy_compaction_needed: true,
                    ..DatabaseCompactionStatus::default()
                })
            })
            .await;
        });

        // Wait until the concurrent refresh is inside spawn_blocking (holding _emit_order).
        tokio::task::spawn_blocking(move || status_in_blocking.wait())
            .await
            .expect("join enter barrier");

        // Let compaction finish while the concurrent refresh is mid-flight, then unblock refresh.
        tokio::task::spawn_blocking(move || allow_compact_finish.wait())
            .await
            .expect("join allow compact finish barrier");
        tokio::time::sleep(Duration::from_millis(20)).await;
        tokio::task::spawn_blocking(move || release_status_read.wait())
            .await
            .expect("join release barrier");
        concurrent_refresh.await.expect("refresh completes");
        compact_done_rx.await.expect("compaction completes");

        let events = drain_events(&mut event_rx);
        let finished_idx = events
            .iter()
            .position(|ev| matches!(ev, CoreEvent::DatabaseCompactionFinished { .. }))
            .expect("DatabaseCompactionFinished must be emitted");

        let post_finish_statuses: Vec<_> = events[finished_idx + 1..]
            .iter()
            .filter_map(|ev| match ev {
                CoreEvent::DatabaseMaintenanceStatusUpdated { status } => Some(status),
                _ => None,
            })
            .collect();
        assert!(
            !post_finish_statuses.is_empty(),
            "expected post-compaction status update, got events: {events:?}"
        );
        for status in &post_finish_statuses {
            assert!(
                !status.compaction_in_progress,
                "post-finish status must never carry stale compaction_in_progress = true: {status:?}"
            );
            assert!(!status.attachment_gc_in_progress);
        }
        assert!(
            !post_finish_statuses
                .last()
                .expect("last status")
                .legacy_compaction_needed,
            "final status must reflect post-compaction state, not stale pre-compaction snapshot"
        );

        // Case 2: If a background task slot is released while a status refresh is mid-await
        // inside spawn_blocking, `is_background_task_running` is read AFTER `.await` so the
        // emitted status already reports `false` rather than a stale `true`.
        let (_hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
        assert!(state.try_spawn_background_task(
            BackgroundTaskKey::AttachmentBlobMaintenance,
            move |_cancel| async move {
                let _ = hold_rx.await;
            },
        ));
        let enter_mid = Arc::new(Barrier::new(2));
        let release_mid = Arc::new(Barrier::new(2));
        let mid_state = Arc::clone(&state);
        let enter_mid_clone = Arc::clone(&enter_mid);
        let release_mid_clone = Arc::clone(&release_mid);
        let mid_refresh = tokio::spawn(async move {
            emit_database_maintenance_status_with(&mid_state, move |_store| {
                enter_mid_clone.wait();
                release_mid_clone.wait();
                Ok(DatabaseCompactionStatus::default())
            })
            .await;
        });

        tokio::task::spawn_blocking(move || enter_mid.wait())
            .await
            .expect("join mid enter barrier");
        assert!(state.cancel_background_task(BackgroundTaskKey::AttachmentBlobMaintenance));
        tokio::task::spawn_blocking(move || release_mid.wait())
            .await
            .expect("join mid release barrier");
        mid_refresh.await.expect("mid refresh completes");

        let mid_events = drain_events(&mut event_rx);
        let mid_status = mid_events
            .iter()
            .find_map(|ev| match ev {
                CoreEvent::DatabaseMaintenanceStatusUpdated { status } => Some(status),
                _ => None,
            })
            .expect("status emitted after mid-await release");
        assert!(
            !mid_status.attachment_gc_in_progress,
            "flags must be read after spawn_blocking completes: {mid_status:?}"
        );
    }

    #[tokio::test]
    async fn attachment_blob_gc_error_and_panic_emit_failed_even_when_status_read_fails() {
        let (state, mut event_rx, mut notice_rx) =
            super::super::tests::test_engine_state_with_config(
                super::super::EngineConfig::default(),
            );

        // 1. Store error during GC + follow-up compaction_status() also errors.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let err_state = Arc::clone(&state);
        assert!(state.try_spawn_background_task_with_release(
            BackgroundTaskKey::AttachmentBlobMaintenance,
            move |_cancel, release| async move {
                handle_attachment_blob_gc_with(
                    &err_state,
                    release,
                    |_store| Err(StoreError::Io(std::io::Error::other("disk I/O failure"))),
                    |_store| Err(StoreError::Io(std::io::Error::other("disk I/O failure"))),
                )
                .await;
                let _ = done_tx.send(());
            },
        ));
        done_rx.await.expect("error gc task finished");
        assert!(!state.is_background_task_running(BackgroundTaskKey::AttachmentBlobMaintenance));

        let events = drain_events(&mut event_rx);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                CoreEvent::AttachmentBlobGcFailed { reason } if reason.contains("disk I/O failure")
            )),
            "expected AttachmentBlobGcFailed on error, got {events:?}"
        );
        let notice = notice_rx.try_recv().expect("error toast");
        assert_eq!(notice.level, NotificationLevel::Error);

        // 2. Panic (JoinError) during GC + follow-up compaction_status() also errors.
        let (panic_done_tx, panic_done_rx) = tokio::sync::oneshot::channel();
        let panic_state = Arc::clone(&state);
        assert!(state.try_spawn_background_task_with_release(
            BackgroundTaskKey::AttachmentBlobMaintenance,
            move |_cancel, release| async move {
                handle_attachment_blob_gc_with(
                    &panic_state,
                    release,
                    |_store| -> StoreResult<shale_store::AttachmentBlobGcReport> {
                        panic!("simulated attachment GC panic");
                    },
                    |_store| Err(StoreError::Io(std::io::Error::other("status unavailable"))),
                )
                .await;
                let _ = panic_done_tx.send(());
            },
        ));
        panic_done_rx.await.expect("panic gc task finished");
        assert!(!state.is_background_task_running(BackgroundTaskKey::AttachmentBlobMaintenance));

        let panic_events = drain_events(&mut event_rx);
        assert!(
            panic_events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::AttachmentBlobGcFailed { .. })),
            "expected AttachmentBlobGcFailed on panic, got {panic_events:?}"
        );
        let panic_notice = notice_rx.try_recv().expect("panic error toast");
        assert_eq!(panic_notice.level, NotificationLevel::Error);
    }

    #[tokio::test]
    async fn compact_database_error_and_panic_emit_failed_even_when_status_read_fails() {
        let (state, mut event_rx, mut notice_rx) =
            super::super::tests::test_engine_state_with_config(
                super::super::EngineConfig::default(),
            );

        // 1. Store error during compaction + status read failure.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let err_state = Arc::clone(&state);
        assert!(state.try_spawn_background_task_with_release(
            BackgroundTaskKey::CompactDatabase,
            move |cancel, release| async move {
                handle_compact_database_with(
                    &err_state,
                    cancel,
                    release,
                    |_store, _cancel| {
                        Err(StoreError::Io(std::io::Error::other("compact I/O error")))
                    },
                    |_store| Err(StoreError::Io(std::io::Error::other("status I/O error"))),
                )
                .await;
                let _ = done_tx.send(());
            },
        ));
        done_rx.await.expect("error compact task finished");
        assert!(!state.is_background_task_running(BackgroundTaskKey::CompactDatabase));

        let events = drain_events(&mut event_rx);
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                CoreEvent::DatabaseCompactionFinished {
                    result: DatabaseCompactionResult::Failed { reason }
                } if reason.contains("compact I/O error")
            )),
            "expected DatabaseCompactionFinished::Failed on error, got {events:?}"
        );
        assert_eq!(
            notice_rx.try_recv().expect("error toast").level,
            NotificationLevel::Error
        );

        // 2. Panic (JoinError) during compaction + status read failure.
        let (panic_done_tx, panic_done_rx) = tokio::sync::oneshot::channel();
        let panic_state = Arc::clone(&state);
        assert!(state.try_spawn_background_task_with_release(
            BackgroundTaskKey::CompactDatabase,
            move |cancel, release| async move {
                handle_compact_database_with(
                    &panic_state,
                    cancel,
                    release,
                    |_store, _cancel| -> StoreResult<ManualCompactionReport> {
                        panic!("simulated compaction panic");
                    },
                    |_store| Err(StoreError::Io(std::io::Error::other("status unavailable"))),
                )
                .await;
                let _ = panic_done_tx.send(());
            },
        ));
        panic_done_rx.await.expect("panic compact task finished");
        assert!(!state.is_background_task_running(BackgroundTaskKey::CompactDatabase));

        let panic_events = drain_events(&mut event_rx);
        assert!(
            panic_events.iter().any(|ev| matches!(
                ev,
                CoreEvent::DatabaseCompactionFinished {
                    result: DatabaseCompactionResult::Failed { .. }
                }
            )),
            "expected DatabaseCompactionFinished::Failed on panic, got {panic_events:?}"
        );
        assert_eq!(
            notice_rx.try_recv().expect("panic toast").level,
            NotificationLevel::Error
        );
    }

    #[test]
    fn attachment_gc_toast_message_includes_unreadable_messages_count() {
        let clean =
            format_attachment_gc_toast_message(&AttachmentBlobMaintenanceSummary::default());
        assert!(clean.contains("consistent"), "{clean:?}");

        let unreadable_only =
            format_attachment_gc_toast_message(&AttachmentBlobMaintenanceSummary {
                unreadable_messages: 3,
                ..AttachmentBlobMaintenanceSummary::default()
            });
        assert!(
            unreadable_only.contains("3 unreadable message attachment rows"),
            "{unreadable_only:?}"
        );

        let both = format_attachment_gc_toast_message(&AttachmentBlobMaintenanceSummary {
            dangling_blob_refs: 2,
            unreadable_messages: 4,
            orphaned_blobs_deleted: 1,
            reclaimed_bytes: 2048,
            ..AttachmentBlobMaintenanceSummary::default()
        });
        assert!(both.contains("2 dangling references"), "{both:?}");
        assert!(
            both.contains("4 unreadable message attachment rows"),
            "{both:?}"
        );
    }
}
