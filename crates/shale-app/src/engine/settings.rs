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

use crate::cli::{APP_VERSION, acknowledge_startup_notice};
use crate::hotkey::{HotkeyCommand, HotkeyReply};

use super::*;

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
                .any(|preset| preset.id == preset_id && preset.is_local_only())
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

/// Stores `preferences` with the voice settings the user chose, whatever voice
/// settings they hold. Returns whether that worked.
pub(super) async fn handle_save_preferences(
    state: &Arc<EngineState>,
    mut preferences: AppPreferences,
) -> bool {
    preferences.voice = state.chosen_voice_settings();
    preferences.sanitize();
    let listed_by_ui = preferences.always_allow_tools.clone();
    state.bind_always_allow_preferences(&mut preferences);
    let store = Arc::clone(&state.store);
    let to_save = preferences.clone();
    let result = tokio::task::spawn_blocking(move || {
        store.set_setting_json(PREFERENCES_SETTING_KEY, &to_save)
    })
    .await
    .map_err(|err| err.to_string())
    .and_then(|written| written.map_err(|err| err.to_string()));
    match result {
        Ok(()) => {
            state.set_cached_preferences(&preferences);
            state.adopt_always_allow_preferences(&preferences);
            state.emit_preferences(preferences);
            state.reevaluate_monthly_spend_guardrail_from_cache();
            return true;
        }
        Err(err) => {
            state.report_persistence_error("Failed to persist preferences", err);
            // Withdrawn grants must ask again even though they are still on disk.
            state.withdraw_unlisted_always_allow(&preferences);
            if preferences.always_allow_tools != listed_by_ui {
                // Windows still show the stale tools as allowed. Correct that list and
                // leave their other unsaved settings as they are.
                state.emit_preferences(preferences);
            }
        }
    }
    false
}

/// Makes `voice` the user's choice and stores it with the other saved preferences.
/// The choice stands when that fails, so the old settings are not used any more.
pub(super) async fn handle_save_voice_settings(
    state: &Arc<EngineState>,
    mut voice: shale_core::VoiceConfig,
) {
    voice.sanitize();
    state.choose_voice_settings(voice);
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
    })
    .await
    {
        // Adds the choice made above.
        Ok(Ok(saved)) => {
            let mut preferences = saved.unwrap_or_else(|| state.current_preferences());
            preferences.sanitize();
            if !handle_save_preferences(state, preferences.clone()).await {
                // Other windows would otherwise still show the old settings.
                state.emit_preferences(preferences);
            }
        }
        // Saving now would replace every other preference with a default.
        Ok(Err(err)) => state.report_persistence_error("Failed to save the voice settings", err),
        Err(err) => tracing::error!(error = %err, "load preferences panicked"),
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
                if presets
                    .iter()
                    .any(|preset| Some(preset.id) == active_preset_id && preset.is_local_only())
                {
                    self.keep_voice_on_local_network();
                }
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

    /// Updates only the cached web search settings.
    pub(super) fn apply_web_search_preference(&self, prefs: &AppPreferences) {
        if let Ok(mut guard) = self.preferences.lock() {
            guard.web_search = prefs.web_search.clone();
            guard.web_search.sanitize();
        }
    }

    /// How long a chat request may wait for response headers, from preferences.
    pub(super) fn response_header_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(
            self.current_preferences().response_header_timeout_secs,
        ))
    }

    /// Tells every window about the saved `preferences`. The voice settings are the
    /// ones the user chose, also while they could not be saved.
    pub(super) fn emit_preferences(&self, mut preferences: AppPreferences) {
        preferences.voice = self.chosen_voice_settings();
        self.emit(CoreEvent::PreferencesLoaded { preferences });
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
    let mut preferences = match store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY) {
        Ok(saved) => saved.unwrap_or_default(),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "failed to load the saved global Quick Ask shortcut; using the default"
            );
            AppPreferences::default()
        }
    };
    preferences.sanitize();
    preferences.global_quick_ask_shortcut
}

/// Saves `shortcut` as the Quick Ask preference and tells every window.
async fn save_accepted_quick_ask_shortcut(state: &Arc<EngineState>, shortcut: String) {
    let store = Arc::clone(&state.store);
    match tokio::task::spawn_blocking(move || {
        store.get_setting_json::<AppPreferences>(PREFERENCES_SETTING_KEY)
    })
    .await
    {
        Ok(Ok(saved)) => {
            let mut preferences = saved.unwrap_or_else(|| state.current_preferences());
            if preferences.global_quick_ask_shortcut != shortcut {
                preferences.global_quick_ask_shortcut = shortcut;
                handle_save_preferences(state, preferences).await;
            }
        }
        // Saving now would replace every other preference with a default.
        Ok(Err(err)) => {
            state.report_persistence_error("Failed to save the global shortcut", err);
        }
        Err(err) => tracing::error!(error = %err, "load preferences panicked"),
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
                save_accepted_quick_ask_shortcut(&saver, shortcut).await;
                let _ = saved_tx.send(());
            });
            let _ = saved_rx.await;
        }
        let status = reply.status;
        s.emit(CoreEvent::GlobalHotkeyStatusUpdated { status });
    });
}
