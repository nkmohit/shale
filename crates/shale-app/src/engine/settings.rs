use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use chrono::Utc;
use shale_core::{
    AppPreferences, AssistantPreset, CoreEvent, CostPeriod, NotificationLevel, PresetId,
    PromptImportMode, PromptLibrary, PromptTemplate, SpendGuardrail, SpendScope, UpdateCheckStatus,
    import_zed_theme_json,
};
use shale_providers::{LinuxPackageFormat, UpdateChecker, UpdateStatus};

use crate::cli::APP_VERSION;

use super::mcp::reconcile_mcp_always_allow_from_preferences;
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

pub(super) async fn handle_check_for_updates(state: &Arc<EngineState>) {
    let checker_res = match &state.config.update_endpoint_override {
        Some(endpoint) => UpdateChecker::with_endpoint(endpoint),
        None => UpdateChecker::new(),
    };
    let checker = match checker_res {
        Ok(c) => c.with_package_format(installed_linux_package_format().await),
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

pub(super) async fn handle_save_preferences(
    state: &Arc<EngineState>,
    mut preferences: AppPreferences,
) {
    preferences.sanitize();
    let store = Arc::clone(&state.store);
    let to_save = preferences.clone();
    match tokio::task::spawn_blocking(move || {
        store.set_setting_json(PREFERENCES_SETTING_KEY, &to_save)
    })
    .await
    {
        Ok(Ok(())) => {
            state.set_cached_preferences(&preferences);
            reconcile_mcp_always_allow_from_preferences(state, &preferences.always_allow_tools);
            state.emit(CoreEvent::PreferencesLoaded { preferences });
            state.reevaluate_monthly_spend_guardrail_from_cache();
        }
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to persist preferences", err);
        }
        Err(err) => tracing::error!(error = %err, "save_preferences panicked"),
    }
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

pub(super) fn dispatch_rebind_global_shortcut(state: &Arc<EngineState>, shortcut: String) {
    let s = Arc::clone(state);
    let daemon = Arc::clone(&state.hotkey_daemon);
    tokio::spawn(async move {
        let fallback_shortcut = shortcut.clone();
        let status = tokio::task::spawn_blocking(move || match daemon.lock() {
            Ok(mut guard) => guard.apply_quick_ask_shortcut(&shortcut),
            Err(_) => shale_core::GlobalHotkeyStatus {
                state: shale_core::GlobalHotkeyState::Error,
                backend: "Global Hotkey".into(),
                shortcut,
                portal_trigger_description: None,
                diagnostic: Some("Global hotkey daemon lock was poisoned.".into()),
                fallback_instructions: None,
            },
        })
        .await
        .unwrap_or_else(|_| shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Error,
            backend: "Global Hotkey".into(),
            shortcut: fallback_shortcut,
            portal_trigger_description: None,
            diagnostic: Some("Hotkey rebind task failed.".into()),
            fallback_instructions: None,
        });
        s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
    });
}

pub(super) fn dispatch_refresh_global_hotkey_status(state: &Arc<EngineState>) {
    let s = Arc::clone(state);
    let daemon = Arc::clone(&state.hotkey_daemon);
    tokio::spawn(async move {
        let store = Arc::clone(&s.store);
        let status = tokio::task::spawn_blocking(move || {
            let configured = store
                .get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
                .ok()
                .flatten()
                .map(|p| p.global_quick_ask_shortcut)
                .unwrap_or_else(|| shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into());
            match daemon.lock() {
                Ok(mut guard) => {
                    if matches!(guard.state(), crate::hotkey::DaemonState::Idle) {
                        guard.apply_quick_ask_shortcut(&configured)
                    } else {
                        guard.status_snapshot(crate::hotkey::QUICK_ASK_SHORTCUT_ID, &configured)
                    }
                }
                Err(_) => shale_core::GlobalHotkeyStatus {
                    state: shale_core::GlobalHotkeyState::Error,
                    backend: "Global Hotkey".into(),
                    shortcut: configured,
                    portal_trigger_description: None,
                    diagnostic: Some("Global hotkey daemon lock was poisoned.".into()),
                    fallback_instructions: None,
                },
            }
        })
        .await
        .unwrap_or_else(|_| shale_core::GlobalHotkeyStatus {
            state: shale_core::GlobalHotkeyState::Error,
            backend: "Global Hotkey".into(),
            shortcut: shale_core::DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT.into(),
            portal_trigger_description: None,
            diagnostic: Some("Hotkey status task failed.".into()),
            fallback_instructions: None,
        });
        s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
    });
}
