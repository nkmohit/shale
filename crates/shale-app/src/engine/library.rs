//! Export, preview and import of the whole library. One of them runs at a time.

use std::path::PathBuf;
use std::sync::Arc;

use shale_core::library::{LibraryImportChoices, LibraryTransferUpdate};
use shale_core::{
    AppPreferences, CoreEvent, FileIdentity, ImportSummary, NotificationLevel, ProviderId,
    SavePermission, WindowId,
};
use shale_providers::own_endpoint_keychain_account;
use shale_store::{LibraryExportOutcome, LibraryImportOutcome, StoreError};

use super::scheduler::{BackgroundTaskCancel, BackgroundTaskKey};
use super::*;

pub(super) enum LibraryTransfer {
    Export {
        destination: PathBuf,
        permission: SavePermission,
    },
    Preview {
        source: PathBuf,
    },
    Import {
        source: PathBuf,
        file: FileIdentity,
        choices: LibraryImportChoices,
    },
}

pub(super) fn dispatch_library_transfer(
    state: &Arc<EngineState>,
    window_id: WindowId,
    transfer: LibraryTransfer,
) {
    let task_state = Arc::clone(state);
    let started = state.try_spawn_background_task(
        BackgroundTaskKey::LibraryTransfer,
        move |cancel| async move {
            run_library_transfer(&task_state, window_id, transfer, cancel).await
        },
    );
    if !started && !state.shutdown.is_cancelled() {
        // The window shows that it is waiting, so it needs an answer in every case.
        state.answer_library_transfer(
            window_id,
            LibraryTransferUpdate::Failed {
                reason:
                    "Another export or import of the library is still running. Try again when it is done."
                        .to_owned(),
            },
        );
    }
}

/// What the blocking part of a transfer did.
enum Finished {
    Answer(LibraryTransferUpdate),
    Imported(LibraryImportOutcome),
}

async fn run_library_transfer(
    state: &Arc<EngineState>,
    window_id: WindowId,
    transfer: LibraryTransfer,
    cancel: BackgroundTaskCancel,
) {
    let store = Arc::clone(&state.store);
    let cancel_flag = cancel.flag();
    // Sets the flag when the app shuts down.
    let bridge_cancel = cancel.clone();
    let bridge = tokio::spawn(async move { bridge_cancel.cancelled().await });
    let result = tokio::task::spawn_blocking(move || match transfer {
        LibraryTransfer::Export {
            destination,
            permission,
        } => Ok(Finished::Answer(
            match store.export_library(&destination, &permission, &cancel_flag)? {
                LibraryExportOutcome::Written(report) => LibraryTransferUpdate::Exported(report),
                LibraryExportOutcome::Taken(existing) => {
                    LibraryTransferUpdate::NeedsReplaceConfirmation {
                        destination,
                        existing,
                    }
                }
            },
        )),
        LibraryTransfer::Preview { source } => {
            let preview = store.preview_library(&source, &cancel_flag)?;
            Ok(Finished::Answer(LibraryTransferUpdate::Previewed {
                source,
                file: preview.file,
                report: preview.report,
            }))
        }
        LibraryTransfer::Import {
            source,
            file,
            choices,
        } => {
            // A new id for each provider, so that no key saved earlier can be under it.
            let new_account = |kind| own_endpoint_keychain_account(kind, ProviderId::new());
            let outcome =
                store.import_library(&source, &file, choices, &new_account, &cancel_flag)?;
            Ok::<_, StoreError>(Finished::Imported(outcome))
        }
    })
    .await;
    bridge.abort();

    let update = match result {
        Ok(Ok(Finished::Answer(update))) => update,
        Ok(Ok(Finished::Imported(outcome))) => state.show_imported_library(outcome).await,
        Ok(Err(StoreError::Stopped)) => LibraryTransferUpdate::Stopped,
        Ok(Err(StoreError::Import(reason))) => LibraryTransferUpdate::Failed { reason },
        Ok(Err(error)) => LibraryTransferUpdate::Failed {
            reason: error.to_string(),
        },
        Err(error) => {
            tracing::error!(error = %error, "library transfer panicked");
            LibraryTransferUpdate::Failed {
                reason: "An internal error interrupted it.".to_owned(),
            }
        }
    };
    if state.shutdown.is_cancelled() {
        return;
    }
    // The user can have left the Settings page while this was running.
    match &update {
        LibraryTransferUpdate::Exported(report) => state.notify(
            NotificationLevel::Success,
            "Library Exported",
            format!("Saved to {}", report.path.display()),
        ),
        LibraryTransferUpdate::Imported(report) => {
            let (level, title) = if report.unfinished.is_some() {
                (NotificationLevel::Warning, "Library Import Not Finished")
            } else {
                (NotificationLevel::Success, "Library Imported")
            };
            state.notify(level, title, report.lines(true).join("\n"));
        }
        LibraryTransferUpdate::Failed { reason } => state.notify(
            NotificationLevel::Error,
            "Library Transfer Failed",
            format!("{reason}\nNothing was written or changed."),
        ),
        LibraryTransferUpdate::NeedsReplaceConfirmation { .. }
        | LibraryTransferUpdate::Previewed { .. }
        | LibraryTransferUpdate::Stopped => {}
    }
    state.answer_library_transfer(window_id, update);
}

impl EngineState {
    fn answer_library_transfer(&self, window_id: WindowId, update: LibraryTransferUpdate) {
        self.emit(CoreEvent::LibraryTransferUpdated {
            window_id,
            update: Box::new(update),
        });
    }

    /// Brings every cache and window up to date after an import.
    async fn show_imported_library(
        self: &Arc<Self>,
        outcome: LibraryImportOutcome,
    ) -> LibraryTransferUpdate {
        // First, because a setting that the user changes now is saved with all others.
        self.reload_preferences_after_import();
        self.clear_tree_cache();
        self.clear_deletion_marks_of_stored_conversations().await;
        for server in outcome.added_servers {
            self.mcp.upsert_server(server).await;
        }
        self.emit_mcp_snapshot();
        self.invalidate_provider_cache();
        self.emit_providers_updated().await;
        self.emit_conversations_loaded().await;
        self.emit_presets_updated().await;
        self.emit_prompt_templates_updated().await;
        self.emit_cost_summary().await;
        let report = outcome.report;
        // Windows that show a chat that gained messages load it again.
        self.emit(CoreEvent::ImportCompleted {
            summary: ImportSummary {
                format: "Shale library".to_owned(),
                conversations_imported: report.added.chats,
                messages_imported: report.added.messages,
                merged_conversations: outcome.extended_chats,
                messages_merged: report.messages_added_to_chats,
                skipped: report.already_here.chats,
                warnings: report.notes.clone(),
            },
        });
        LibraryTransferUpdate::Imported(report)
    }

    /// Runs in the lane of saved preferences, so that it shows what was saved last.
    fn reload_preferences_after_import(self: &Arc<Self>) {
        let state = Arc::clone(self);
        self.enqueue_lane(LaneKey::Preferences, async move {
            let store = Arc::clone(&state.store);
            let loaded = tokio::task::spawn_blocking(move || {
                store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
            })
            .await;
            match loaded {
                Ok(Ok(Some(mut preferences))) => {
                    preferences.sanitize();
                    if preferences != state.current_preferences() {
                        state.set_cached_preferences(&preferences);
                        state.emit(CoreEvent::PreferencesLoaded { preferences });
                        state.reevaluate_monthly_spend_guardrail_from_cache();
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "could not reload preferences after an import");
                }
                Err(error) => tracing::error!(error = %error, "load preferences panicked"),
            }
        });
    }
}
