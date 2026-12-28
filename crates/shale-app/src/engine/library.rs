//! Export, preview and import of the whole library. One of them runs at a time.

use std::path::PathBuf;
use std::sync::Arc;

use shale_core::library::{LibraryImportChoices, LibraryTransferUpdate};
use shale_core::{
    CoreEvent, FileIdentity, ImportSummary, McpServerConfig, NotificationLevel, ProviderId,
    SavePermission, WindowId,
};
use shale_providers::own_endpoint_keychain_account;
use shale_store::{LibraryExportOutcome, LibraryImportOutcome, StoreError};

use super::preferences::reload_preferences;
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
    let is_import = matches!(transfer, LibraryTransfer::Import { .. });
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
            if is_import {
                state.show_interrupted_import().await
            } else {
                LibraryTransferUpdate::Interrupted {
                    reason: "An internal error interrupted it.".to_owned(),
                }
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
        LibraryTransferUpdate::Interrupted { reason } => state.notify(
            NotificationLevel::Error,
            "Library Transfer Interrupted",
            reason.clone(),
        ),
        LibraryTransferUpdate::NeedsReplaceConfirmation { .. }
        | LibraryTransferUpdate::Previewed { .. }
        | LibraryTransferUpdate::Stopped => {}
    }
    state.answer_library_transfer(window_id, update);
}

impl EngineState {
    pub(super) fn answer_library_transfer(
        &self,
        window_id: WindowId,
        update: LibraryTransferUpdate,
    ) {
        self.emit(CoreEvent::LibraryTransferUpdated {
            window_id,
            update: Box::new(update),
        });
    }

    /// Brings every cache and list up to date with what an import has saved.
    async fn refresh_after_import(self: &Arc<Self>, added_servers: Vec<McpServerConfig>) {
        // First, because a setting that the user changes now is saved with all others.
        self.reload_preferences_after_import();
        self.clear_tree_cache();
        self.clear_deletion_marks_of_stored_conversations().await;
        for server in added_servers {
            self.mcp.upsert_server(server).await;
        }
        self.invalidate_mcp_snapshot_secrets();
        self.emit_mcp_snapshot();
        self.invalidate_provider_cache();
        self.invalidate_provider_snapshot_hydration();
        self.emit_providers_updated().await;
        self.emit_conversations_loaded().await;
        self.emit_presets_updated().await;
        self.emit_prompt_templates_updated().await;
        self.emit_cost_summary().await;
    }

    /// Shows what is stored after an import that panicked. Each of its steps is saved or
    /// not, but nobody knows which ones were.
    pub(super) async fn show_interrupted_import(self: &Arc<Self>) -> LibraryTransferUpdate {
        let store = Arc::clone(&self.store);
        let servers = match tokio::task::spawn_blocking(move || store.list_mcp_servers()).await {
            Ok(Ok(servers)) => servers,
            Ok(Err(error)) => {
                tracing::warn!(error = %error, "could not load MCP servers after an import");
                Vec::new()
            }
            Err(error) => {
                tracing::error!(error = %error, "load MCP servers panicked");
                Vec::new()
            }
        };
        let is_new = |server: &McpServerConfig| self.mcp.status(&server.id).is_none();
        self.refresh_after_import(servers.into_iter().filter(is_new).collect())
            .await;
        LibraryTransferUpdate::Interrupted {
            reason: "An internal error interrupted the import. Parts of the library may have been added. You can import the same file again: what is here already is skipped.".to_owned(),
        }
    }

    async fn show_imported_library(
        self: &Arc<Self>,
        outcome: LibraryImportOutcome,
    ) -> LibraryTransferUpdate {
        self.refresh_after_import(outcome.added_servers).await;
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
            reload_preferences(&state).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{AppPreferences, Conversation};
    use shale_store::sync::PREFERENCES_SETTING_KEY;

    use super::*;

    /// Turning web search off takes effect before it is saved, and so does withdrawing a grant.
    #[tokio::test]
    async fn reload_after_an_import_keeps_what_the_user_just_turned_off() {
        let (state, mut event_rx) = super::super::tests::test_engine_state();
        state.preferences_loaded.store(true, Ordering::SeqCst);
        let mut stored = AppPreferences::default();
        stored.web_search.enabled = true;
        state.set_cached_preferences(&stored);
        state.apply_web_search_preference(&AppPreferences::default());
        // The import saved another budget, and the row still has the older values.
        stored.monthly_budget_usd = 70.0;
        stored.always_allow_tools = vec!["files::read".into()];
        state
            .store
            .set_setting_json(PREFERENCES_SETTING_KEY, &stored)
            .unwrap();

        state.reload_preferences_after_import();
        let shown = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let CoreEvent::PreferencesLoaded { preferences } = event_rx.recv().await.unwrap()
                {
                    break preferences;
                }
            }
        })
        .await
        .expect("the windows get the new settings");
        for preferences in [shown, state.current_preferences()] {
            assert_eq!(preferences.monthly_budget_usd, 70.0);
            assert!(!preferences.web_search.enabled);
            assert_eq!(preferences.always_allow_tools, [""; 0]);
        }
    }

    /// After a panic, nobody knows which steps of an import were saved.
    #[tokio::test]
    async fn interrupted_library_import_shows_what_is_stored_and_claims_nothing_565() {
        let (state, mut event_rx) = super::super::tests::test_engine_state();
        let conversation = Conversation::new("Imported");
        state.store.create_conversation(&conversation).unwrap();
        state
            .store
            .upsert_mcp_server(&McpServerConfig {
                id: "imported".into(),
                name: "Imported".into(),
                transport: shale_core::McpTransport::Http {
                    url: "https://a.example/mcp".into(),
                    headers: Default::default(),
                },
                enabled: false,
                tool_timeout_secs: None,
            })
            .unwrap();

        let update = state.show_interrupted_import().await;
        let LibraryTransferUpdate::Interrupted { reason } = update else {
            panic!("{update:?}");
        };
        assert!(reason.contains("may have been added"), "{reason}");
        assert!(!reason.contains("Nothing was"), "{reason}");
        let (mut shows_chat, mut shows_server) = (false, false);
        while let Ok(event) = event_rx.try_recv() {
            match event {
                CoreEvent::ConversationsLoaded { conversations, .. } => {
                    shows_chat = conversations.iter().any(|c| c.id == conversation.id);
                }
                CoreEvent::McpServersUpdated { servers, .. } => {
                    shows_server = servers.iter().any(|(server, _)| server.id == "imported");
                }
                _ => {}
            }
        }
        assert!(shows_chat && shows_server);
    }
}
