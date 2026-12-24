//! Backup of the whole database, and restores that wait for the next start.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shale_core::{CoreEvent, NotificationLevel};
use shale_store::{StoreResult, cancel_pending_restore, prepare_restore};

use super::EngineState;
use super::import_export::{default_export_dir, sandbox_refusal};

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
