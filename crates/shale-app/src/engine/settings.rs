use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::Utc;
use shale_core::{
    AppPreferences, AssistantPreset, CoreEvent, CostPeriod, NotificationLevel, PresetId,
    PromptImportMode, PromptLibrary, PromptTemplate, SpendGuardrail, SpendScope, UpdateCheckStatus,
    import_zed_theme_json,
};
use shale_providers::{UpdateChecker, UpdateStatus};

use crate::cli::APP_VERSION;
use crate::hotkey::{HotkeyCommand, HotkeyReply};

use super::mcp::reconcile_mcp_always_allow_from_preferences;
use super::preferences::{
    edit_stored_preferences, read_preferences, reject_change_based_on_defaults, write_preferences,
};
use super::*;

pub(super) async fn handle_select_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let id_str = preset_id.to_string();
    match tokio::task::spawn_blocking(move || store.set_setting(ACTIVE_PRESET_SETTING_KEY, &id_str))
        .await
    {
        Ok(Ok(())) => state.emit_presets_updated().await,
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Preset Error", format!("{err}"));
        }
        Err(err) => tracing::error!(error = %err, "select preset panicked"),
    }
}

pub(super) async fn handle_check_for_updates(state: &Arc<EngineState>) {
    let checker_res = match &state.config.update_endpoint_override {
        Some(endpoint) => UpdateChecker::with_endpoint(endpoint),
        None => UpdateChecker::new(),
    }
    .and_then(|checker| match &state.config.update_public_key_override {
        Some(public_key) => checker.with_release_public_key(public_key),
        None => Ok(checker),
    });
    let checker = match checker_res {
        Ok(c) => c,
        Err(err) => {
            let message = err.to_string();
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::Error {
                    message: message.clone(),
                },
            });
            state.notify(NotificationLevel::Warning, "Update Check Failed", message);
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
            state.notify(
                NotificationLevel::Success,
                "Up to Date",
                format!("Shale v{APP_VERSION} is the latest release."),
            );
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
            state.emit(CoreEvent::UpdateCheckCompleted {
                status: UpdateCheckStatus::Error {
                    message: message.clone(),
                },
            });
            state.notify(NotificationLevel::Warning, "Update Check Failed", message);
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
    preferences: AppPreferences,
    based_on_loaded: bool,
) {
    if based_on_loaded {
        handle_save_preferences(state, preferences).await;
    } else {
        reject_change_based_on_defaults(state).await;
    }
}

/// Returns whether the preferences were saved. The user is told when they were not.
pub(super) async fn handle_save_preferences(
    state: &Arc<EngineState>,
    mut preferences: AppPreferences,
) -> bool {
    preferences.sanitize();
    let store = Arc::clone(&state.store);
    let to_save = preferences.clone();
    match tokio::task::spawn_blocking(move || write_preferences(&store, &to_save)).await {
        Ok(Ok(())) => {
            state.set_cached_preferences(&preferences);
            reconcile_mcp_always_allow_from_preferences(state, &preferences.always_allow_tools);
            state.emit(CoreEvent::PreferencesLoaded { preferences });
            state.reevaluate_monthly_spend_guardrail_from_cache();
            return true;
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist preferences", err);
        }
        Err(err) => tracing::error!(error = %err, "save_preferences panicked"),
    }
    state.emit(CoreEvent::PreferencesNotSaved);
    false
}

pub(super) async fn handle_save_preset(state: &Arc<EngineState>, preset: AssistantPreset) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || store.upsert_preset(&preset)).await {
        Ok(Ok(())) => state.emit_presets_updated().await,
        Ok(Err(err)) => {
            state.notify(
                NotificationLevel::Error,
                "Preset Save Failed",
                format!("{err}"),
            );
        }
        Err(err) => tracing::error!(error = %err, "save preset panicked"),
    }
}

pub(super) async fn handle_delete_preset(state: &Arc<EngineState>, preset_id: PresetId) {
    let store = Arc::clone(&state.store);
    let target_str = preset_id.to_string();
    match tokio::task::spawn_blocking(move || {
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
            state.clear_cached_preset(preset_id);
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
                "Prompt Library Imported",
                format!(
                    "Added {}, updated {}, skipped {} templates.",
                    report.added, report.updated, report.skipped
                ),
            );
        }
        Ok(Err(err)) => {
            state.notify(NotificationLevel::Error, "Prompt Import Failed", err);
        }
        Err(err) => tracing::error!(error = %err, "import prompt templates panicked"),
    }
}

pub(super) async fn handle_import_zed_theme(state: &Arc<EngineState>, json: String) {
    match import_zed_theme_json(&json) {
        Ok(themes) => {
            let count = themes.len();
            let store = Arc::clone(&state.store);
            let to_save = themes.clone();
            match tokio::task::spawn_blocking(move || {
                let mut existing: BTreeMap<String, shale_core::ShaleThemeTokens> = store
                    .get_setting_json::<Vec<shale_core::ShaleThemeTokens>>(
                        IMPORTED_THEMES_SETTING_KEY,
                    )?
                    .unwrap_or_default()
                    .into_iter()
                    .map(|t| (t.name.clone(), t))
                    .collect();
                for t in to_save {
                    existing.insert(t.name.clone(), t);
                }
                let merged: Vec<_> = existing.into_values().collect();
                store.set_setting_json(IMPORTED_THEMES_SETTING_KEY, &merged)
            })
            .await
            {
                Ok(Ok(())) => {
                    state.emit(CoreEvent::ThemesImported { themes });
                    state.notify(
                        NotificationLevel::Success,
                        "Theme Imported",
                        format!("Imported {count} Zed theme(s)."),
                    );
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
                self.emit(CoreEvent::PresetsUpdated {
                    presets,
                    active_preset_id,
                });
            }
            Ok(Err(err)) => {
                self.notify(
                    NotificationLevel::Error,
                    "Preset Error",
                    format!("Failed to load presets: {err}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "blocking task panicked while loading presets");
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
                    "Prompt Library Error",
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

    /// How long a chat request may wait for response headers, from preferences.
    pub(super) fn response_header_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(
            self.current_preferences().response_header_timeout_secs,
        ))
    }

    pub(super) fn set_cached_preferences(&self, prefs: &AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            *guard = prefs.clone();
        }
        // Reset monthly alert floor if the user raised their budget above current spend,
        // so future crossings against the new budget fire cleanly.
        let cached_monthly_spend = self.cost_cache.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .and_then(|cache| cache.summaries.get(&CostPeriod::Last30Days))
                .map(|s| s.total_cost_usd)
        });
        if let Some(spend) = cached_monthly_spend {
            let warning_ratio = (prefs.budget_warning_pct / 100.0).clamp(0.01, 1.0);
            let guardrail =
                SpendGuardrail::from_budget_ratio(prefs.monthly_budget_usd, warning_ratio);
            let current_status = guardrail.evaluate(SpendScope::Monthly, spend, 0.0).status;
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
