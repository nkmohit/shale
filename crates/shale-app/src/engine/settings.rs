use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use shale_core::{
    AppPreferences, AssistantPreset, CoreEvent, ImportedZedTheme, LOCAL_PRIVATE_PRESET_ID,
    ModelPricing, NotificationLevel, PresetId, PromptImportMode, PromptLibrary, PromptTemplate,
    ProviderPrice, SpendGuardrail, SpendScope, StoredData, UpdateCheckStatus, UpdateDownloadStatus,
    import_zed_themes,
};
use shale_providers::{
    LinuxPackageFormat, UpdateChecker, UpdateDownloadOptions, UpdateDownloadPhase, UpdateError,
    UpdateStatus, download_verified_asset_with_options, update_endpoint_is_loopback,
};

use crate::cli::{APP_VERSION, acknowledge_startup_notice};
use crate::hotkey::{HotkeyCommand, HotkeyReply};

use super::import_export::default_export_dir;
use super::preferences::{
    edit_stored_preferences, ensure_preferences_loaded, read_preferences,
    reject_change_based_on_defaults,
};
use super::scheduler::{BackgroundTaskCancel, BackgroundTaskKey};
use super::tool_scope::remember_server_limit;
use super::*;

/// Whether speech must not go to a hosted service while `preset` is active. A copy of "Local
/// Private" on a compatible server only has the promise and no local provider.
fn keeps_voice_local(preset: &AssistantPreset) -> bool {
    preset.is_local_only() || preset.stays_local()
}

pub(super) async fn handle_select_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let id_str = preset_id.to_string();
    let voice_state = Arc::clone(state);
    match tokio::task::spawn_blocking(move || {
        // Before the save, because the window shows the preset as active even
        // when the save fails.
        if store.list_presets().is_ok_and(|presets| {
            presets
                .iter()
                .any(|preset| preset.id == preset_id && keeps_voice_local(preset))
        }) {
            voice_state.keep_voice_on_local_network();
        }
        store.set_setting(ACTIVE_PRESET_SETTING_KEY, &id_str)
    })
    .await
    {
        Ok(Ok(())) => state.emit_presets_updated().await,
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Preset Error", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "select preset panicked"),
    }
}

/// Reads the marker that the `.deb`, `.rpm` and Flatpak packages install next to
/// the binary (`<prefix>/bin/shale` and `<prefix>/share/shale/package-format`).
///
/// Returns `None` for every other installation, such as an AppImage, a tarball
/// or a local build.
pub(super) fn linux_package_format_for(executable: &Path) -> Option<LinuxPackageFormat> {
    let prefix = executable.parent()?.parent()?;
    let marker_path = prefix.join("share/shale/package-format");
    let marker = match std::fs::read_to_string(&marker_path) {
        Ok(marker) => marker,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(error = %err, "could not read the installed package format");
            return None;
        }
    };
    let format = LinuxPackageFormat::from_marker(&marker);
    if format.is_none() {
        tracing::warn!("installed package format marker is not recognized");
    }
    format
}

async fn installed_linux_package_format() -> Option<LinuxPackageFormat> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let detected = tokio::task::spawn_blocking(|| match std::env::current_exe() {
        Ok(executable) => linux_package_format_for(&executable),
        Err(err) => {
            tracing::warn!(error = %err, "could not locate the running executable");
            None
        }
    })
    .await;
    match detected {
        Ok(format) => format,
        Err(err) => {
            tracing::error!(error = %err, "package format detection panicked");
            None
        }
    }
}

/// Minimum interval between progress events emitted during update downloads.
const UPDATE_PROGRESS_EVENT_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateCheckTrigger {
    Manual,
    Startup,
}

/// Fail-closed check for whether the persisted active assistant preset requires
/// suppressing outbound startup update checks.
///
/// Returns `false` only when no active preset is stored (`Ok(None)` or blank)
/// or when the active preset is cleanly read and does not stay local. Store
/// errors, unparseable non-empty preset IDs, and missing/unrecognized preset
/// IDs (including `LOCAL_PRIVATE_PRESET_ID`) return `true`.
fn active_preset_stays_local_in_store(store: &Store) -> bool {
    let active_raw = match store.get_setting(ACTIVE_PRESET_SETTING_KEY) {
        Ok(Some(raw)) => raw,
        Ok(None) => return false,
        Err(err) => {
            tracing::warn!(
                error = %err,
                "could not read active preset setting; skipping startup update check"
            );
            return true;
        }
    };
    let trimmed = active_raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(preset_id) = trimmed.parse::<PresetId>() else {
        tracing::warn!(
            "stored active preset id could not be parsed; skipping startup update check"
        );
        return true;
    };
    if preset_id == LOCAL_PRIVATE_PRESET_ID {
        return true;
    }
    match store.get_preset(preset_id) {
        Ok(preset) => keeps_voice_local(&preset),
        Err(shale_store::StoreError::NotFound { .. }) => {
            tracing::warn!(
                %preset_id,
                "stored active preset id was not found; skipping startup update check"
            );
            true
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                %preset_id,
                "could not read active preset; skipping startup update check"
            );
            true
        }
    }
}

/// Fail-closed check for whether a restored startup conversation is local-only.
fn conversation_stays_local_in_store(store: &Store, conversation_id: ConversationId) -> bool {
    let conversation = match store.get_conversation(conversation_id) {
        Ok(conversation) => conversation,
        Err(shale_store::StoreError::NotFound { .. }) => return false,
        Err(err) => {
            tracing::warn!(
                error = %err,
                %conversation_id,
                "could not read startup conversation; skipping startup update check"
            );
            return true;
        }
    };
    if let Some(params) = conversation.model_params {
        return params.local_only;
    }
    let Some(preset_id) = conversation.preset_id else {
        return false;
    };
    if preset_id == LOCAL_PRIVATE_PRESET_ID {
        return true;
    }
    match store.get_preset(preset_id) {
        Ok(preset) => keeps_voice_local(&preset),
        Err(err) => {
            tracing::warn!(
                error = %err,
                %preset_id,
                "could not read preset for startup conversation; skipping startup update check"
            );
            true
        }
    }
}

async fn active_preset_stays_local(
    state: &Arc<EngineState>,
    initial_conv_id: Option<ConversationId>,
) -> bool {
    let prefs = state.current_preferences();
    if !prefs.check_updates_on_startup || prefs.model_params.local_only {
        return true;
    }
    let store = Arc::clone(&state.store);
    tokio::task::spawn_blocking(move || {
        active_preset_stays_local_in_store(&store)
            || initial_conv_id
                .is_some_and(|conv_id| conversation_stays_local_in_store(&store, conv_id))
    })
    .await
    .unwrap_or(true)
}

/// Runs one opt-in background update check at startup, skipping cleanly if
/// local-only preferences, active preset, or restored conversation forbid
/// outbound checks, if store state is unreadable (fail-closed), or if the
/// engine is shutting down.
pub(super) fn spawn_startup_update_check(
    state: &Arc<EngineState>,
    initial_conv_id: Option<ConversationId>,
) {
    let s = Arc::clone(state);
    tokio::spawn(async move {
        tokio::select! {
            biased;
            () = s.shutdown.cancelled() => {}
            () = async {
                if active_preset_stays_local(&s, initial_conv_id).await {
                    tracing::debug!(
                        "skipping opt-in startup update check because local-only privacy mode is active or unreadable"
                    );
                    return;
                }
                handle_check_for_updates_with_trigger(&s, UpdateCheckTrigger::Startup).await;
            } => {}
        }
    });
}

pub(super) async fn handle_check_for_updates(state: &Arc<EngineState>) {
    handle_check_for_updates_with_trigger(state, UpdateCheckTrigger::Manual).await;
}

async fn handle_check_for_updates_with_trigger(
    state: &Arc<EngineState>,
    trigger: UpdateCheckTrigger,
) {
    let endpoint = state.config.update_endpoint_override.clone();
    let public_key = state.config.update_public_key_override.clone();
    // Reads the OS proxy settings and certificate store, which block.
    let built = tokio::task::spawn_blocking(move || {
        match endpoint {
            Some(endpoint) => UpdateChecker::with_endpoint(endpoint),
            None => UpdateChecker::new(),
        }
        .and_then(|checker| match &public_key {
            Some(public_key) => checker.with_release_public_key(public_key),
            None => Ok(checker),
        })
    })
    .await;
    let checker_res = built.unwrap_or_else(|err| Err(UpdateError::Network(err.to_string())));
    let checker = match checker_res {
        Ok(c) => c.with_package_format(installed_linux_package_format().await),
        Err(err) => {
            let message = err.to_string();
            match trigger {
                UpdateCheckTrigger::Manual => {
                    state.emit(CoreEvent::UpdateCheckCompleted {
                        status: UpdateCheckStatus::Error {
                            message: message.clone(),
                        },
                    });
                    state.notify(NotificationLevel::Warning, "Update Check Failed", message);
                }
                UpdateCheckTrigger::Startup => {
                    tracing::debug!(error = %message, "opt-in startup update check could not initialize");
                }
            }
            return;
        }
    };

    match checker.check_latest_release(APP_VERSION).await {
        Ok(UpdateStatus::UpToDate) => {
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::UpToDate {
                    current_version: APP_VERSION.to_owned(),
                },
            });
            if trigger == UpdateCheckTrigger::Manual {
                state.notify(
                    NotificationLevel::Success,
                    "Up to Date",
                    format!("Shale v{APP_VERSION} is the latest release."),
                );
            }
        }
        Ok(UpdateStatus::UpdateAvailable(info)) => {
            let latest_version = info.version.to_string();
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::UpdateAvailable {
                    current_version: APP_VERSION.to_owned(),
                    latest_version: latest_version.clone(),
                    tag: info.tag,
                    release_url: info.release_url,
                    release_notes: info.release_notes,
                    asset_name: info.asset_name,
                    asset_url: info.asset_url,
                    expected_sha256: info.expected_sha256,
                },
            });
            state.notify(
                NotificationLevel::Info,
                "Update Available",
                format!("Shale v{latest_version} is available (installed: v{APP_VERSION})."),
            );
        }
        Err(err) => {
            let message = err.to_string();
            match trigger {
                UpdateCheckTrigger::Manual => {
                    state.emit(CoreEvent::UpdateCheckCompleted {
                        status: UpdateCheckStatus::Error {
                            message: message.clone(),
                        },
                    });
                    state.notify(NotificationLevel::Warning, "Update Check Failed", message);
                }
                UpdateCheckTrigger::Startup => {
                    tracing::debug!(error = %message, "opt-in startup update check failed");
                }
            }
        }
    }
}

/// Starts a single-flight, cancellable, SHA-256 verified release asset download.
pub(super) fn dispatch_download_verified_update(
    state: &Arc<EngineState>,
    version: String,
    asset_name: String,
    asset_url: String,
    expected_sha256: String,
) {
    let s = Arc::clone(state);
    if !state.try_spawn_background_task(
        BackgroundTaskKey::DownloadVerifiedUpdate,
        move |cancel| async move {
            handle_download_verified_update(
                &s,
                version,
                asset_name,
                asset_url,
                expected_sha256,
                cancel,
            )
            .await;
        },
    ) && !state.shutdown.is_cancelled()
    {
        state.notify(
            NotificationLevel::Info,
            "Update Download In Progress",
            "An update download is already running. Wait for it to finish or cancel it first.",
        );
    }
}

/// Cancels an active update download, if any, so its partial file is removed.
pub(super) fn cancel_update_download(state: &Arc<EngineState>) {
    state.cancel_background_task(BackgroundTaskKey::DownloadVerifiedUpdate);
}

async fn handle_download_verified_update(
    state: &Arc<EngineState>,
    version: String,
    asset_name: String,
    asset_url: String,
    expected_sha256: String,
    cancel: BackgroundTaskCancel,
) {
    let destination_dir = default_export_dir(state.config.export_dir_override.as_deref());
    let allow_loopback = state
        .config
        .update_endpoint_override
        .as_deref()
        .is_some_and(update_endpoint_is_loopback);
    let options = UpdateDownloadOptions {
        allow_loopback,
        ..UpdateDownloadOptions::default()
    };

    state.emit(CoreEvent::UpdateDownloadUpdated {
        status: UpdateDownloadStatus::Downloading {
            version: version.clone(),
            asset_name: asset_name.clone(),
            downloaded_bytes: 0,
            total_bytes: None,
        },
    });

    let mut last_progress_emit = Instant::now();
    let result = download_verified_asset_with_options(
        &asset_url,
        &asset_name,
        &expected_sha256,
        &destination_dir,
        &options,
        cancel.token().clone(),
        |phase| match phase {
            UpdateDownloadPhase::Downloading {
                downloaded_bytes,
                total_bytes,
            } => {
                if last_progress_emit.elapsed() >= UPDATE_PROGRESS_EVENT_INTERVAL {
                    last_progress_emit = Instant::now();
                    state.emit(CoreEvent::UpdateDownloadUpdated {
                        status: UpdateDownloadStatus::Downloading {
                            version: version.clone(),
                            asset_name: asset_name.clone(),
                            downloaded_bytes,
                            total_bytes,
                        },
                    });
                }
            }
            UpdateDownloadPhase::Verifying => {
                state.emit(CoreEvent::UpdateDownloadUpdated {
                    status: UpdateDownloadStatus::Verifying {
                        version: version.clone(),
                        asset_name: asset_name.clone(),
                    },
                });
            }
        },
    )
    .await;

    match result {
        Ok(verified) => {
            if let Ok(mut guard) = state.verified_update_path.lock() {
                *guard = Some(verified.path.clone());
            }
            let file_path = verified.path.display().to_string();
            state.emit(CoreEvent::UpdateDownloadUpdated {
                status: UpdateDownloadStatus::Verified {
                    version,
                    asset_name: asset_name.clone(),
                    file_path: file_path.clone(),
                    sha256: verified.sha256,
                },
            });
            state.notify(
                NotificationLevel::Success,
                "Update Verified",
                format!("SHA-256 verified for {asset_name}. Saved to {file_path}."),
            );
        }
        Err(UpdateError::Cancelled) => {
            state.emit(CoreEvent::UpdateDownloadUpdated {
                status: UpdateDownloadStatus::Cancelled {
                    version,
                    asset_name,
                },
            });
        }
        Err(err) => {
            let is_mismatch = matches!(err, UpdateError::ChecksumMismatch { .. });
            let message = if is_mismatch {
                format!("{err}. The unverified partial file was deleted.")
            } else {
                err.to_string()
            };
            state.emit(CoreEvent::UpdateDownloadUpdated {
                status: UpdateDownloadStatus::Failed {
                    version,
                    asset_name,
                    message: message.clone(),
                },
            });
            let title = if is_mismatch {
                "Update Verification Failed"
            } else {
                "Update Download Failed"
            };
            state.notify(NotificationLevel::Error, title, message);
        }
    }
}

/// Reveals the verified update installer downloaded during this session in the
/// system file manager. Refuses any path that was not verified by this engine.
pub(super) async fn handle_reveal_verified_update(state: &Arc<EngineState>, file_path: String) {
    let expected = state
        .verified_update_path
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let Some(verified_path) = expected.filter(|saved| saved == Path::new(&file_path)) else {
        state.notify(
            NotificationLevel::Warning,
            "Could Not Reveal Update",
            "Only the installer verified during this session can be revealed.",
        );
        return;
    };

    let opener = state.config.knowledge_source_opener.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        let meta = std::fs::symlink_metadata(&verified_path)?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "verified installer path is no longer a regular file",
            ));
        }
        opener.launch(KnowledgeSourceAction::Reveal {
            path: &verified_path,
        })
    })
    .await;

    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Could Not Reveal Update",
                err.to_string(),
            );
        }
        Err(err) => {
            tracing::error!(error = %err, "reveal verified update task panicked");
            state.notify(
                NotificationLevel::Error,
                "Could Not Reveal Update",
                "An internal error occurred while revealing the verified installer.",
            );
        }
    }
}

/// Saves a full preferences snapshot sent by the UI.
///
/// `based_on_loaded` tells whether the stored preferences had been loaded when the UI sent
/// the snapshot. If not, the snapshot is made of defaults plus one change, and saving it
/// would wipe the stored settings, so the stored ones are (re)loaded instead.
pub(super) async fn handle_save_preferences_snapshot(
    state: &Arc<EngineState>,
    mut preferences: AppPreferences,
    based_on_loaded: bool,
) {
    if based_on_loaded {
        // Another window may have set a price that this one does not know yet.
        preferences.provider_prices = state.current_preferences().provider_prices;
        handle_save_preferences(state, preferences, None).await;
    } else {
        reject_change_based_on_defaults(state).await;
    }
}

/// Stores `preferences` with the voice settings the user chose, whatever voice
/// settings they hold. Returns whether the preferences were saved. The user is told when they were not.
///
/// `base` holds the stored preferences that they were made from. A sync can have written
/// newer values since then, which stay where the two do not differ.
pub(super) async fn handle_save_preferences(
    state: &Arc<EngineState>,
    mut preferences: AppPreferences,
    base: Option<Box<AppPreferences>>,
) -> bool {
    preferences.voice = state.chosen_voice_settings();
    preferences.sanitize();
    state.keep_latest_web_search(&mut preferences);
    let listed_by_ui = preferences.always_allow_tools.clone();
    state.bind_always_allow_preferences(&mut preferences);
    let store = Arc::clone(&state.store);
    let to_save = preferences.clone();
    let result = tokio::task::spawn_blocking(move || {
        let mut embeddings_changed = false;
        let saved = store.update_preferences(|stored| {
            let mut next = to_save;
            if let Some(base) = &base {
                next.keep_synced_changes(base, stored);
            }
            embeddings_changed = stored.knowledge_embeddings != next.knowledge_embeddings;
            *stored = next;
            Ok(())
        })?;
        Ok::<_, shale_store::StoreError>((saved, embeddings_changed))
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|written| written.map_err(|err| err.to_string()));
    match result {
        Ok((saved, embeddings_changed)) => {
            preferences = saved;
            // The user may have changed it again while this was being written.
            state.cache_saved_preferences(&mut preferences);
            state.resize_ollama_catalogs();
            state.adopt_always_allow_preferences(&preferences);
            state.emit_preferences(preferences);
            state.reevaluate_monthly_spend_guardrail_from_cache();
            if embeddings_changed {
                // Folder cards show coverage for the configured embedding model.
                let s = Arc::clone(state);
                state.enqueue_lane(LaneKey::KnowledgeFolders, async move {
                    s.emit_knowledge_folders_updated().await;
                });
            }
            return true;
        }
        Err(err) => {
            state.report_persistence_error("Failed to persist preferences", err);
            state.keep_latest_web_search(&mut preferences);
            // Withdrawn grants must ask again even though they are still on disk.
            state.withdraw_unlisted_always_allow(&preferences);
            if preferences.always_allow_tools != listed_by_ui {
                // Windows still show the stale tools as allowed. Correct that list and
                // leave their other unsaved settings as they are.
                state.emit_preferences(preferences);
            } else {
                // The window that saved may have dropped a grant that others show.
                state.emit_always_allow();
            }
        }
    }
    state.emit(CoreEvent::PreferencesNotSaved);
    false
}

/// Applies one change to the stored preferences and tells every window.
///
/// Runs on [`LaneKey::Preferences`], so no other save can land between the read and the write.
pub(super) async fn handle_change_preference(
    state: &Arc<EngineState>,
    change: shale_core::PreferenceChange,
) {
    // Saved and announced even if nothing changed: the window that sent the change waits to see
    // its value come back.
    let edit = |preferences: &mut AppPreferences| change.apply_to(preferences);
    if !edit_stored_preferences(state, edit).await {
        state.emit(CoreEvent::PreferenceChangeFailed { change });
    }
}

/// Makes `voice` the user's choice and stores it with the other saved preferences.
/// The choice stands when that fails, so the old settings are not used any more.
pub(super) async fn handle_save_voice_settings(
    state: &Arc<EngineState>,
    mut voice: shale_core::VoiceConfig,
) {
    // Loading makes the stored settings the chosen ones, so it comes first.
    if !ensure_preferences_loaded(state).await {
        reject_change_based_on_defaults(state).await;
        return;
    }
    voice.sanitize();
    state.choose_voice_settings(voice);
    // Saving adds the choice made above. When it fails, every window is still shown
    // that choice and not the old settings.
    edit_stored_preferences(state, |_| {}).await;
}

/// Sets or removes the price of one card. Replies that were already made keep theirs.
pub(super) async fn handle_set_provider_price(
    state: &Arc<EngineState>,
    provider_id: ProviderId,
    base_url: String,
    rates: Option<ModelPricing>,
) {
    edit_stored_preferences(state, |preferences| {
        preferences
            .provider_prices
            .retain(|price| price.provider_id != provider_id);
        preferences
            .provider_prices
            .extend(rates.map(|rates| ProviderPrice {
                provider_id,
                base_url,
                rates,
            }));
    })
    .await;
}

pub(super) async fn handle_save_preset(state: &Arc<EngineState>, preset: AssistantPreset) {
    let store = Arc::clone(&state.store);
    let to_save = preset.clone();
    let error = match tokio::task::spawn_blocking(move || store.upsert_preset(&to_save)).await {
        Ok(Ok(())) => None,
        Ok(Err(err)) => Some(err.to_string()),
        Err(err) => {
            tracing::error!(error = %err, "save preset panicked");
            Some("Shale ran into an internal error.".to_owned())
        }
    };
    if let Some(error) = error {
        state.notify(
            NotificationLevel::Error,
            "Preset Save Failed",
            format!(
                "Your changes to \"{}\" were not saved. {error}",
                preset.name
            ),
        );
        // The editor of the window that sent it shows the text again.
        state.emit(CoreEvent::PresetNotSaved { preset });
    }
    // Also after a failure: the windows then use the stored preset again.
    state.emit_presets_updated().await;
}

pub(super) async fn handle_delete_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let target_str = preset_id.to_string();
    match tokio::task::spawn_blocking(move || {
        remember_server_limit(&store, preset_id)?;
        let deleted = store.delete_preset(preset_id)?;
        if deleted
            && store.get_setting(ACTIVE_PRESET_SETTING_KEY)?.as_deref() == Some(target_str.as_str())
        {
            store.delete_setting(ACTIVE_PRESET_SETTING_KEY)?;
        }
        Ok::<_, shale_store::StoreError>(deleted)
    })
    .await
    {
        Ok(Ok(_)) => {
            state.note_deleted_preset();
            state.emit_presets_updated().await;
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Preset Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete preset panicked"),
    }
}

pub(super) async fn handle_save_prompt_template(
    state: &Arc<EngineState>,
    mut template: PromptTemplate,
) {
    let store = Arc::clone(&state.store);
    template.updated_at = Utc::now().timestamp_millis();
    match tokio::task::spawn_blocking(move || store.upsert_prompt_template(&template)).await {
        Ok(Ok(())) => state.emit_prompt_templates_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Prompt Template Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save prompt template panicked"),
    }
}

pub(super) async fn handle_delete_prompt_template(state: &Arc<EngineState>, command: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.delete_prompt_template(&command)).await {
        Ok(Ok(_)) => state.emit_prompt_templates_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Prompt Template Delete Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "delete prompt template panicked"),
    }
}

pub(super) async fn handle_restore_builtin_prompt_templates(state: &Arc<EngineState>) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.restore_builtin_prompt_templates()).await {
        Ok(Ok((restored, skipped))) => {
            state.emit_prompt_templates_updated().await;
            let mut message = match restored {
                0 => "No built-in prompts were missing.".to_owned(),
                count => format!(
                    "Restored {}.",
                    shale_ui::theme::count_label(
                        count as u64,
                        "built-in prompt",
                        "built-in prompts",
                    )
                ),
            };
            let level = if skipped.is_empty() {
                NotificationLevel::Success
            } else {
                if restored == 0 {
                    message.clear();
                } else {
                    message.push(' ');
                }
                message.push_str(&format!(
                    "Not restored, because other prompts use these commands: {}.",
                    skipped.join(", ")
                ));
                NotificationLevel::Warning
            };
            state.notify(level, "Built-in Prompts", message);
        }
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Prompt Restore Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "restore built-in prompts panicked"),
    }
}

pub(super) async fn handle_acknowledge_startup_notice(state: &Arc<EngineState>, id: String) {
    let store = Arc::clone(&state.store);
    let saved = tokio::task::spawn_blocking(move || acknowledge_startup_notice(&store, &id)).await;
    match saved {
        Ok(Ok(())) => {}
        // The only consequence is that the notice returns at the next start.
        Ok(Err(err)) => tracing::warn!(error = %err, "failed to save a dismissed notice"),
        Err(err) => tracing::warn!(error = %err, "saving a dismissed notice did not finish"),
    }
}

pub(super) async fn handle_record_prompt_template_use(state: &Arc<EngineState>, command: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.record_prompt_template_use(&command)).await {
        Ok(Ok(true)) => state.emit_prompt_templates_updated().await,
        Ok(Ok(false)) => {}
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "failed to record prompt template usage");
        }
        Err(err) => tracing::error!(error = %err, "record prompt template use panicked"),
    }
}

pub(super) async fn handle_import_prompt_templates(
    state: &Arc<EngineState>,
    json: String,
    mode: PromptImportMode,
) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        let existing = store
            .list_prompt_templates()
            .map_err(|err| err.to_string())?;
        let mut library = PromptLibrary::from_templates(existing);
        let report = library
            .import_json(&json, mode)
            .map_err(|err| err.to_string())?;
        store
            .replace_all_prompt_templates(library.all())
            .map_err(|err| err.to_string())?;
        Ok::<_, String>(report)
    })
    .await
    {
        Ok(Ok(report)) => {
            state.emit_prompt_templates_updated().await;
            state.notify(
                NotificationLevel::Success,
                "Prompts imported",
                format!(
                    "Added {}, updated {}, skipped {} templates.",
                    report.added, report.updated, report.skipped
                ),
            );
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Prompt import failed", err);
        }
        Err(err) => tracing::error!(error = %err, "import prompt templates panicked"),
    }
}

pub(super) async fn handle_import_zed_theme(state: &Arc<EngineState>, json: String) {
    let parsed = match tokio::task::spawn_blocking(move || import_zed_themes(&json)).await {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::error!(error = %err, "Zed theme parsing task panicked");
            state.notify(
                NotificationLevel::Error,
                "Theme Import Failed",
                format!("Reading the theme failed: {err}"),
            );
            return;
        }
    };
    match parsed {
        Ok(imported) => {
            let (level, message) = theme_import_notice(&imported);
            let themes: Vec<_> = imported.into_iter().map(|theme| theme.tokens).collect();
            let store = Arc::clone(&state.store);
            let to_save = themes.clone();
            match tokio::task::spawn_blocking(move || {
                super::themes::merge_imported_themes(&store, &to_save)
            })
            .await
            {
                Ok(Ok(())) => {
                    state.emit(CoreEvent::ThemesImported { themes });
                    state.notify(level, "Theme Imported", message);
                }
                Ok(Err(err)) => {
                    tracing::error!(error = %err, "failed to persist imported Zed themes");
                    state.notify(
                        NotificationLevel::Error,
                        "Theme Import Failed",
                        format!("Could not persist imported theme(s): {err}"),
                    );
                }
                Err(err) => {
                    tracing::error!(error = %err, "import_zed_theme persistence task panicked");
                    state.notify(
                        NotificationLevel::Error,
                        "Theme Import Failed",
                        format!("Theme persistence task failed: {err}"),
                    );
                }
            }
        }
        Err(err) => {
            state.notify(
                NotificationLevel::Error,
                "Theme Import Failed",
                format!("{err}"),
            );
        }
    }
}

/// Builds the notification for a finished import. It is a warning if colors were corrected or are
/// hard to read, and names them for the first few themes.
fn theme_import_notice(imported: &[ImportedZedTheme]) -> (NotificationLevel, String) {
    const MAX_DESCRIBED_THEMES: usize = 3;

    let mut message = format!(
        "Imported {}.",
        shale_ui::theme::count_label(imported.len() as u64, "Zed theme", "Zed themes"),
    );
    let notes: Vec<String> = imported
        .iter()
        .filter_map(|theme| {
            let summary = theme.contrast.summary()?;
            Some(format!("{}: {summary}", theme.tokens.name))
        })
        .collect();
    if notes.is_empty() {
        return (NotificationLevel::Success, message);
    }
    for note in notes.iter().take(MAX_DESCRIBED_THEMES) {
        message.push('\n');
        message.push_str(note);
    }
    let hidden = notes.len().saturating_sub(MAX_DESCRIBED_THEMES);
    if hidden > 0 {
        message.push_str(&format!("\n{hidden} more theme(s) had similar changes."));
    }
    (NotificationLevel::Warning, message)
}

impl EngineState {
    pub(super) async fn emit_presets_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || {
            let presets = store.list_presets()?;
            let active = store
                .get_setting(ACTIVE_PRESET_SETTING_KEY)?
                .and_then(|raw| raw.parse::<PresetId>().ok());
            Ok::<_, shale_store::StoreError>((presets, active))
        })
        .await
        {
            Ok(Ok((presets, active_preset_id))) => {
                if presets
                    .iter()
                    .any(|preset| Some(preset.id) == active_preset_id && keeps_voice_local(preset))
                {
                    self.keep_voice_on_local_network();
                }
                self.emit(CoreEvent::PresetsUpdated {
                    presets,
                    active_preset_id,
                });
            }
            Ok(Err(err)) => {
                self.report_unreadable(StoredData::Presets, err.to_string());
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading presets");
                self.report_unreadable(StoredData::Presets, INTERNAL_ERROR.into());
            }
        }
    }

    pub(super) async fn emit_prompt_templates_updated(self: &Arc<Self>) {
        let store = Arc::clone(&self.store);
        match tokio::task::spawn_blocking(move || store.list_prompt_templates()).await {
            Ok(Ok(templates)) => {
                self.emit(CoreEvent::PromptTemplatesUpdated { templates });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Prompts error",
                    format!("Failed to load prompt templates: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "blocking task panicked while loading prompt templates"
                );
            }
        }
    }

    pub(super) fn current_preferences(&self) -> AppPreferences {
        self.preferences
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Updates only the cached web search settings.
    pub(super) fn apply_web_search_preference(&self, prefs: &AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            guard.web_search = prefs.web_search.clone();
            guard.web_search.sanitize();
        }
    }

    /// Replaces the web search settings in `preferences`, which may be older, with the ones in
    /// effect. Each change takes effect before its save is queued, so without this an earlier
    /// save that is still in line would turn web search on again after the user turned it off.
    pub(super) fn keep_latest_web_search(&self, preferences: &mut AppPreferences) {
        if let Ok(guard) = self.preferences.lock() {
            preferences.web_search = guard.web_search.clone();
        }
    }

    /// How long a chat request may wait for response headers, from preferences.
    pub(super) fn response_header_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(
            self.current_preferences().response_header_timeout_secs,
        ))
    }

    /// Maximum number of consecutive tool-calling rounds per turn, from preferences.
    pub(super) fn max_tool_rounds(&self) -> usize {
        self.current_preferences().max_tool_rounds.clamp(
            shale_core::MIN_MAX_TOOL_ROUNDS,
            shale_core::MAX_MAX_TOOL_ROUNDS,
        ) as usize
    }

    /// Replaces the cached preferences after `saved` was written, except for the web
    /// search settings, which take their latest value from the cache.
    ///
    /// Both happen under one lock. Otherwise a change between them, such as turning web
    /// search off, would be undone here and then also in the save that is waiting for it.
    pub(super) fn cache_saved_preferences(&self, saved: &mut AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            saved.web_search = guard.web_search.clone();
            *guard = saved.clone();
        }
        self.reset_monthly_alert_floor(saved);
    }

    pub(super) fn set_cached_preferences(&self, prefs: &AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            *guard = prefs.clone();
        }
        self.reset_monthly_alert_floor(prefs);
    }

    fn reset_monthly_alert_floor(&self, prefs: &AppPreferences) {
        // Reset monthly alert floor if the user raised their budget above current spend,
        // so future crossings against the new budget fire cleanly.
        if let Some(spend) = self.cached_monthly_spend() {
            let warning_ratio = (prefs.budget_warning_pct / 100.0).clamp(0.01, 1.0);
            let guardrail =
                SpendGuardrail::from_budget_ratio(prefs.monthly_budget_usd, warning_ratio);
            let current_status = guardrail
                .evaluate(SpendScope::Monthly, spend.known_usd, 0.0)
                .status;
            if let Ok(mut alert) = self.budget_alert_state.lock()
                && current_status < alert.last_notified_status
            {
                alert.last_notified_status = current_status;
            }
        }
    }
}

/// Reads the saved Quick Ask accelerator so the hotkey daemon can register it at
/// startup, falling back to the default when none is saved or it is unreadable.
#[must_use]
pub fn persisted_quick_ask_shortcut(store: &Store) -> String {
    let saved = read_preferences(store).unwrap_or_else(|err| {
        tracing::warn!(
            error = %err,
            "failed to load the saved global Quick Ask shortcut; using the default"
        );
        None
    });
    saved
        .map(|decoded| decoded.preferences)
        .unwrap_or_default()
        .global_quick_ask_shortcut
}

/// Whether the user wants a launch to open the last chat. Unreadable preferences count
/// as the default; bootstrap reports them.
#[must_use]
pub fn persisted_restore_last_conversation(store: &Store) -> bool {
    read_preferences(store)
        .ok()
        .flatten()
        .map(|decoded| decoded.preferences)
        .unwrap_or_default()
        .restore_last_conversation
}

/// Reads the saved preferences so that the first frame already shows the right theme. The
/// engine loads them again and reports any problem to the user.
#[must_use]
pub fn persisted_startup_preferences(store: &Store) -> AppPreferences {
    match read_preferences(store) {
        Ok(saved) => saved
            .map(|decoded| decoded.preferences)
            .unwrap_or_else(AppPreferences::for_new_profile),
        Err(err) => {
            tracing::warn!(error = %err, "failed to load the saved theme for the first frame");
            AppPreferences::default()
        }
    }
}

/// Forwards `command` to the app's hotkey daemon and broadcasts the resulting
/// status. A rebind is saved only once the daemon accepts it, so a rejected
/// shortcut never replaces the working one at the next start. Runs on its own
/// FIFO lane so consecutive rebinds apply, and report, in the order the user
/// made them.
pub(super) fn dispatch_hotkey_command(state: &Arc<EngineState>, command: HotkeyCommand) {
    let s = Arc::clone(state);
    state.enqueue_lane(LaneKey::GlobalHotkey, async move {
        let (shortcut, is_rebind) = match &command {
            HotkeyCommand::RebindQuickAsk { shortcut } => (shortcut.clone(), true),
            HotkeyCommand::RefreshStatus => {
                (s.current_preferences().global_quick_ask_shortcut, false)
            }
        };
        let reply = match &s.config.hotkey_requests {
            Some(requests) => tokio::select! {
                biased;
                // A portal prompt can outlast the app; never delay engine shutdown.
                () = s.shutdown.cancelled() => return,
                reply = requests.request(command) => reply,
            },
            None => None,
        };
        let reply = reply.unwrap_or_else(|| HotkeyReply {
            status: shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Inactive,
                backend: "Global Hotkey".into(),
                shortcut: shortcut.clone(),
                portal_trigger_description: None,
                diagnostic: Some("Global hotkey daemon is not running.".into()),
                fallback_instructions: None,
            },
            // With no daemon configured nothing can reject the choice. A dropped
            // request has an unknown result, so it is not saved.
            accepted_rebind: is_rebind && s.config.hotkey_requests.is_none(),
        });
        if reply.accepted_rebind {
            // Runs on the preferences lane so it cannot interleave with another
            // save, and finishes first so the status below is what windows show last.
            let (saved_tx, saved_rx) = tokio::sync::oneshot::channel::<()>();
            let saver = Arc::clone(&s);
            s.enqueue_lane(LaneKey::Preferences, async move {
                edit_stored_preferences(&saver, |preferences| {
                    preferences.global_quick_ask_shortcut = shortcut;
                })
                .await;
                let _ = saved_tx.send(());
            });
            let _ = saved_rx.await;
        }
        let status = reply.status;
        s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_preset_stays_local_fails_closed_on_ambiguous_or_broken_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("startup_local_fail_closed.db");
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Store::open(&db_path, secrets).expect("open store");

        // 1. No active preset setting -> false.
        assert!(!active_preset_stays_local_in_store(&store));

        // 2. Non-local built-in preset -> false.
        let non_local = shale_core::builtin_presets()
            .into_iter()
            .find(|preset| !keeps_voice_local(preset))
            .expect("non-local built-in preset");
        store
            .set_setting(ACTIVE_PRESET_SETTING_KEY, &non_local.id.to_string())
            .expect("set non-local preset");
        assert!(!active_preset_stays_local_in_store(&store));

        // 3. Unparseable non-empty active preset id -> fail closed (true).
        store
            .set_setting(ACTIVE_PRESET_SETTING_KEY, "not-a-valid-preset-uuid")
            .expect("set invalid preset id");
        assert!(active_preset_stays_local_in_store(&store));

        // 4. Unrecognized valid UUID not present in presets -> fail closed (true).
        let unknown_id = PresetId::new();
        store
            .set_setting(ACTIVE_PRESET_SETTING_KEY, &unknown_id.to_string())
            .expect("set unknown preset id");
        assert!(active_preset_stays_local_in_store(&store));

        // 5. LOCAL_PRIVATE_PRESET_ID stays local even if its row was removed.
        let _ = store.delete_preset(LOCAL_PRIVATE_PRESET_ID);
        store
            .set_setting(
                ACTIVE_PRESET_SETTING_KEY,
                &LOCAL_PRIVATE_PRESET_ID.to_string(),
            )
            .expect("set local private preset id");
        assert!(active_preset_stays_local_in_store(&store));

        // 6. Store error reading preset JSON -> fail closed (true).
        store
            .set_setting(ACTIVE_PRESET_SETTING_KEY, &non_local.id.to_string())
            .expect("restore non-local preset id");
        let raw_conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        raw_conn
            .execute(
                "UPDATE presets SET data_json = '{corrupt-json' WHERE id = ?1",
                rusqlite::params![non_local.id.to_string()],
            )
            .expect("corrupt preset json");
        assert!(active_preset_stays_local_in_store(&store));

        // 7. Store error reading app_settings -> fail closed (true).
        raw_conn
            .execute("DROP TABLE app_settings", [])
            .expect("drop app_settings");
        assert!(active_preset_stays_local_in_store(&store));
    }

    #[test]
    fn conversation_stays_local_respects_params_preset_and_fails_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("startup_conv_local.db");
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Store::open(&db_path, secrets).expect("open store");

        let mut hosted = shale_core::Conversation::new("Hosted chat");
        hosted.model_params = Some(ModelParams {
            local_only: false,
            ..ModelParams::default()
        });
        store.create_conversation(&hosted).expect("create hosted");
        assert!(!conversation_stays_local_in_store(&store, hosted.id));

        let mut local_conv = shale_core::Conversation::new("Local chat");
        local_conv.model_params = Some(ModelParams {
            local_only: true,
            ..ModelParams::default()
        });
        store
            .create_conversation(&local_conv)
            .expect("create local");
        assert!(conversation_stays_local_in_store(&store, local_conv.id));

        let mut preset_only = shale_core::Conversation::new("Local preset chat");
        preset_only.model_params = None;
        preset_only.preset_id = Some(LOCAL_PRIVATE_PRESET_ID);
        store
            .create_conversation(&preset_only)
            .expect("create preset-only");
        assert!(conversation_stays_local_in_store(&store, preset_only.id));

        // Corrupt params_json fails closed (true).
        let raw_conn = rusqlite::Connection::open(&db_path).expect("raw sqlite");
        raw_conn
            .execute(
                "UPDATE conversations SET params_json = '{bad-json' WHERE id = ?1",
                rusqlite::params![hosted.id.to_string()],
            )
            .expect("corrupt params_json");
        assert!(conversation_stays_local_in_store(&store, hosted.id));
    }
}
