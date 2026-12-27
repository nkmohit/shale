//! Preferences: stored values, unsaved changes, theme, text size and shortcuts.

use std::collections::BTreeMap;

use shale_core::late_keychain_note;
use shale_core::mcp::parse_scoped_tool_key;
use shale_core::shortcut::{GlobalShortcut, Platform, parse_shortcut};
use shale_core::{
    AppCommand, AppPreferences, DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT, ExportFormat, GlobalHotkeyState,
    ModelParams, ShaleThemeTokens,
};

use crate::actions::global_shortcut_rules;

use shale_core::PreferenceChange;

use super::ShaleUiState;
use super::types::{PreferenceSaveProgress, UnconfirmedPreference};

impl ShaleUiState {
    /// Applies a preference change in this window and queues it to be saved.
    ///
    /// A system prompt written in an open chat belongs to that chat, and so does every parameter
    /// in a chat with a preset from its folder. These are recorded on the chat instead, see
    /// [`Self::bind_edited_conversation`].
    pub fn change_preference(&mut self, change: PreferenceChange) {
        let is_chat_open = self.workspace_selection.is_some();
        let stays_in_chat = match &change {
            PreferenceChange::ShowTimestamps(_) => false,
            PreferenceChange::SystemPrompt(_) => is_chat_open,
            PreferenceChange::MaxTokens(_)
            | PreferenceChange::Temperature(_)
            | PreferenceChange::TopP(_) => is_chat_open && self.is_folder_preset_chat(),
        };
        let write_to = |params: &mut ModelParams| match &change {
            PreferenceChange::SystemPrompt(prompt) => params.system_prompt.clone_from(prompt),
            PreferenceChange::MaxTokens(limit) => params.max_tokens = *limit,
            PreferenceChange::Temperature(temperature) => params.temperature = *temperature,
            PreferenceChange::TopP(top_p) => params.top_p = *top_p,
            PreferenceChange::ShowTimestamps(_) => {}
        };
        match &change {
            PreferenceChange::ShowTimestamps(show) => self.show_timestamps = *show,
            PreferenceChange::SystemPrompt(prompt) => self.set_system_prompt(prompt.clone()),
            _ => {
                write_to(&mut self.model_params);
                self.selection_follows_conversation = false;
            }
        }
        if stays_in_chat {
            return;
        }
        // Written to the last saved values too: this is no choice of a model, so saving it must
        // not make this window's model the shared default.
        let default = self.workspace_selection.as_mut().map(|s| &mut s.params);
        let saved = [
            &mut self.saved_chat_settings,
            &mut self.default_chat_settings,
        ];
        for params in saved
            .into_iter()
            .flatten()
            .map(|settings| &mut settings.params)
            .chain(default)
        {
            write_to(params);
        }
        let setting = std::mem::discriminant(&change);
        self.unconfirmed_preferences
            .retain(|pending| std::mem::discriminant(&pending.change) != setting);
        self.unconfirmed_preferences.push(UnconfirmedPreference {
            change,
            progress: PreferenceSaveProgress::Waiting,
            changed_at: std::time::Instant::now(),
        });
    }

    /// Drops unsaved edits of the parameters that a preset has just replaced.
    pub(crate) fn forget_unsaved_param_edits(&mut self) {
        self.unconfirmed_preferences
            .retain(|pending| matches!(pending.change, PreferenceChange::ShowTimestamps(_)));
    }

    /// Returns the preference changes to send now and marks them as sent. Includes changes
    /// that could not be saved before, so that they are saved with the next one that can.
    pub fn take_unsent_preference_changes(&mut self) -> Vec<PreferenceChange> {
        self.unconfirmed_preferences
            .iter_mut()
            .filter(|pending| pending.progress != PreferenceSaveProgress::Sent)
            .map(|pending| {
                pending.progress = PreferenceSaveProgress::Sent;
                pending.change.clone()
            })
            .collect()
    }

    /// Looks up the theme named by [`Self::active_theme_name`] among the built-in and then the
    /// imported themes. Returns `None` while an imported theme is not loaded (or unreadable).
    #[must_use]
    pub fn active_theme(&self) -> Option<ShaleThemeTokens> {
        crate::theme::builtin_theme_by_name(&self.active_theme_name).or_else(|| {
            self.custom_themes
                .iter()
                .find(|theme| theme.name == self.active_theme_name)
                .cloned()
        })
    }

    /// Returns [`Self::active_theme`], or Shale Dark or Shale Light when it is not available.
    #[must_use]
    pub fn effective_theme(&self) -> ShaleThemeTokens {
        self.active_theme().unwrap_or_else(|| {
            if self.is_dark {
                crate::theme::shale_dark_tokens()
            } else {
                crate::theme::shale_light_tokens()
            }
        })
    }

    /// Returns the active base prose font size in pixels (`12.0..=18.0`).
    #[must_use]
    pub fn ui_font_size_px(&self) -> f32 {
        (14.0 * self.ui_font_scale).clamp(12.0, 18.0)
    }

    /// Sets the UI font size in pixels (`12.0..=18.0`) and updates `ui_font_scale`.
    pub fn set_ui_font_px(&mut self, px_size: f32) {
        self.ui_font_scale = px_size.clamp(12.0, 18.0) / 14.0;
    }

    /// Sets the global UI zoom factor (`0.85..=1.40`, i.e. `85%`–`140%`).
    pub fn set_ui_font_scale(&mut self, scale: f32) {
        self.ui_font_scale = crate::theme::clamp_ui_font_scale(scale);
    }

    /// Steps the global UI zoom factor by `delta` (typically `±0.05`), snapping to the
    /// nearest `5%` increment and clamping to `0.85..=1.40`.
    pub fn step_ui_font_scale(&mut self, delta: f32) {
        let stepped = ((self.ui_font_scale + delta) * 20.0).round() / 20.0;
        self.set_ui_font_scale(stepped);
    }

    /// Takes over the theme settings of `preferences`.
    pub fn load_theme_choice(&mut self, preferences: &AppPreferences) {
        self.active_theme_name = preferences.active_theme_name.clone();
        self.is_dark = preferences.is_dark;
        self.theme_follows_system = preferences.theme_follows_system;
        self.system_light_theme = preferences.system_light_theme.clone();
        self.system_dark_theme = preferences.system_dark_theme.clone();
        self.sync_theme_with_system();
    }

    /// While following the system, makes the theme for its current appearance the active one.
    pub fn sync_theme_with_system(&mut self) {
        if !self.theme_follows_system {
            return;
        }
        self.is_dark = self.system_is_dark;
        self.active_theme_name = if self.system_is_dark {
            self.system_dark_theme.clone()
        } else {
            self.system_light_theme.clone()
        };
    }

    /// Snapshots current workspace settings into a sanitized [`AppPreferences`] ready for persistence.
    #[must_use]
    pub fn to_preferences(&self) -> AppPreferences {
        let mut always_allow: Vec<String> = self
            .always_allow_tools
            .iter()
            .filter(|k| parse_scoped_tool_key(k).is_some())
            .cloned()
            .collect();
        always_allow.sort();

        let chat_settings = self
            .default_chat_settings
            .clone()
            .filter(|_| self.saved_chat_settings.as_ref() == Some(&self.chat_settings()))
            .unwrap_or_else(|| self.chat_settings());
        let mut prefs = AppPreferences {
            language: self.language,
            send_mode: self.send_mode,
            active_theme_name: self.active_theme_name.clone(),
            is_dark: self.is_dark,
            theme_follows_system: self.theme_follows_system,
            system_light_theme: self.system_light_theme.clone(),
            system_dark_theme: self.system_dark_theme.clone(),
            ui_font_scale: self.ui_font_scale,
            prose_size_px: self.prose_size_px,
            code_size_px: self.code_size_px,
            line_height: self.line_height,
            compact_density: self.compact_density,
            show_perf_chip: self.show_perf_chip,
            show_timestamps: self.show_timestamps,
            sidebar_collapsed: self.sidebar_collapsed,
            // Making room for the artifact pane is not the user's choice.
            inspector_collapsed: self.inspector_collapsed
                && !self.artifact_pane.restore_inspector_on_close,
            artifact_pane_open: self.artifact_pane.open,
            artifact_pane_width_px: self.artifact_pane.width_px,
            reduced_motion: self.reduced_motion,
            always_visible_focus_rings: self.always_visible_focus_rings,
            monthly_budget_usd: self.monthly_budget_usd,
            budget_warning_pct: self.budget_warning_pct,
            response_header_timeout_secs: self.response_header_timeout_secs,
            max_tool_rounds: self.max_tool_rounds,
            auto_context_mode: self.auto_context_mode,
            auto_compact_threshold_pct: self.auto_compact_threshold_pct,
            ollama: self.ollama.clone(),
            confirm_over_budget_send: self.confirm_over_budget_send,
            // Owned by the engine, which keeps its own copy when saving.
            provider_prices: self.provider_prices.clone(),
            auto_title_mode: self.auto_title_mode,
            notification_duration: self.notification_duration,
            system_notifications: self.system_notifications,
            check_updates_on_startup: self.check_updates_on_startup,
            knowledge_rag_enabled: self.knowledge_rag_enabled,
            global_quick_ask_shortcut: self.global_quick_ask_shortcut.clone(),
            keybindings: self.keybindings.clone(),
            keep_in_tray: self.keep_in_tray,
            restore_last_conversation: self.restore_last_conversation,
            knowledge_embeddings: self.knowledge_embeddings.clone(),
            web_search: self.web_search.clone(),
            voice: self.voice.clone(),
            always_allow_tools: always_allow,
            // Owned by the engine, which fills in its own copy when saving.
            always_allow_schema_fingerprints: BTreeMap::new(),
            active_provider_id: chat_settings.provider_id,
            active_provider_id_is_exact: chat_settings.provider_id_is_exact,
            active_model_was_picked: chat_settings.model_was_picked,
            active_scanned_url: chat_settings.scanned_url,
            active_provider: chat_settings.provider,
            active_model_id: chat_settings.model_id,
            active_model_is_stand_in: chat_settings.is_stand_in,
            model_params: chat_settings.params,
        };
        prefs.sanitize();
        prefs
    }

    /// Returns whether this window still shows defaults because the engine has not sent it
    /// the stored preferences yet.
    #[must_use]
    pub const fn awaits_stored_preferences(&self) -> bool {
        self.multi_window_scoped && !self.preferences_hydrated
    }

    /// Builds the command that saves the preferences after the user changed one of them.
    ///
    /// Only what changed since they were last loaded or saved here is saved. Values that
    /// another window or a sync wrote in the meantime stay as they are.
    pub fn save_preferences_command(&mut self) -> AppCommand {
        if !self.awaits_stored_preferences() {
            let preferences = self.preferences_to_save();
            let base = std::mem::replace(&mut self.preferences_base, preferences.clone());
            return AppCommand::SavePreferences {
                preferences,
                base: Some(Box::new(base)),
            };
        }
        let preferences = self.to_preferences();
        let states = &mut self.preference_states_before_hydration;
        if states.is_empty() {
            // A new window starts with the language of the app instead of the default one.
            states.push(AppPreferences {
                language: self.language_at_start,
                ..Self::default().to_preferences()
            });
        }
        // The same change made again adds no step, but the earlier steps are sent again.
        if states.last() != Some(&preferences) {
            states.push(preferences);
        }
        AppCommand::SavePreferenceChanges {
            states: states.clone(),
        }
    }

    /// Returns [`Self::to_preferences`] to be saved now.
    ///
    /// A model or parameter chosen in this window since the last save becomes the default for
    /// new windows. Without such a choice, the default stays what another window made it.
    pub fn preferences_to_save(&mut self) -> AppPreferences {
        let preferences = self.to_preferences();
        let own = self.chat_settings();
        if self.saved_chat_settings.as_ref() != Some(&own) {
            self.default_chat_settings = Some(own.clone());
            self.saved_chat_settings = Some(own);
        }
        preferences
    }

    /// The shortcut to show wherever the interface tells the user how to open Quick Ask.
    #[must_use]
    pub fn quick_ask_shortcut_label(&self) -> String {
        match self.global_hotkey_status.state {
            GlobalHotkeyState::Active => self.global_hotkey_status.shortcut.clone(),
            // No system-wide shortcut works, but the one inside Shale does.
            GlobalHotkeyState::Degraded | GlobalHotkeyState::PermissionDenied => {
                format_global_shortcut_display(DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT)
            }
            GlobalHotkeyState::Inactive | GlobalHotkeyState::Error => {
                format_global_shortcut_display(if self.saved_shortcut_problem().is_some() {
                    DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT
                } else {
                    &self.global_quick_ask_shortcut
                })
            }
        }
    }

    /// Quick Ask rows for the shortcut lists. The shortcut inside Shale does not
    /// change with the system-wide one, so it gets its own row when they differ.
    #[must_use]
    pub fn quick_ask_shortcut_rows(&self) -> Vec<(&'static str, String)> {
        self.quick_ask_shortcut_rows_with_in_app(Some(format_global_shortcut_display(
            DEFAULT_GLOBAL_QUICK_ASK_SHORTCUT,
        )))
    }

    /// Quick Ask rows using the live in-app `ToggleQuickAsk` label from GPUI's keymap.
    #[must_use]
    pub fn quick_ask_shortcut_rows_with_in_app(
        &self,
        in_app: Option<String>,
    ) -> Vec<(&'static str, String)> {
        let configured = self.quick_ask_shortcut_label();
        let mut rows = vec![("Quick Ask Spotlight", configured)];
        if let Some(in_app) = in_app
            && rows[0].1 != in_app
        {
            rows.push(("Quick Ask (inside Shale)", in_app));
        }
        rows
    }

    /// Returns merged keymap overrides (`keymap.json` file overrides under `AppPreferences::keybindings`).
    #[must_use]
    pub fn effective_keybindings(&self) -> Vec<shale_core::shortcut::KeymapOverrideBlock> {
        shale_core::shortcut::merge_keymap_overrides(&self.file_keybindings, &self.keybindings)
    }

    /// Returns global shortcut validation rules aware of the active in-app keybinding overrides.
    #[must_use]
    pub fn global_shortcut_rules(&self) -> shale_core::shortcut::ShortcutRules {
        let merged = self.effective_keybindings();
        if merged.is_empty() {
            global_shortcut_rules().clone()
        } else {
            shale_core::shortcut::ShortcutRules::for_platform(Platform::current())
                .with_in_app_shortcuts(crate::actions::in_app_shortcuts_with_overrides(&merged))
        }
    }

    /// Validates a global shortcut accelerator string against the active customized in-app shortcuts.
    pub fn validate_global_shortcut(&self, raw: &str) -> Result<String, String> {
        let rules = self.global_shortcut_rules();
        validate_global_shortcut_input_with(raw, &rules)
    }

    /// Why the saved global shortcut is not used, if the rules refuse it.
    #[must_use]
    pub fn saved_shortcut_problem(&self) -> Option<String> {
        self.validate_global_shortcut(&self.global_quick_ask_shortcut)
            .err()
    }

    /// Description text shown on the external IDE/app config import card in `Settings → Data & Portability`.
    #[must_use]
    pub fn data_external_config_description(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "Import MCP servers and provider definitions from existing AI tools. OS keychain is unavailable — extracted secrets stay in volatile memory for this session only (cleared on restart). A key for a provider that Shale already has is not imported while the keychain is unavailable. ",
                late_keychain_note!()
            )
        } else {
            "Import MCP servers and provider definitions from existing AI tools. Extracted secrets are stored in the OS keychain."
        }
    }
}

/// Derives a safe, path-traversal-free export filename from a conversation title.
///
/// Always produces a descriptive slug (never bare `"conversation.md"` / `"conversation.json"`).
#[must_use]
pub fn sanitized_export_filename(title: &str, format: ExportFormat) -> String {
    let ext = match format {
        ExportFormat::Markdown => "md",
        ExportFormat::Json => "json",
        ExportFormat::Html(_) => "html",
    };
    let stem = shale_core::export_filename_stem(title)
        .filter(|stem| stem != "conversation")
        .unwrap_or_else(|| "shale-thread".to_owned());
    format!("{stem}.{ext}")
}

/// Validates a global shortcut accelerator string in the UI against the default in-app rules.
/// Returns the canonical form of the shortcut, or the reason to show the user.
pub fn validate_global_shortcut_input(raw: &str) -> Result<String, String> {
    validate_global_shortcut_input_with(raw, global_shortcut_rules())
}

/// Validates a global shortcut accelerator string against `rules`.
pub fn validate_global_shortcut_input_with(
    raw: &str,
    rules: &shale_core::shortcut::ShortcutRules,
) -> Result<String, String> {
    let shortcut = parse_shortcut(raw).map_err(|err| format!("Invalid shortcut: {err}."))?;
    rules
        .check(shortcut)
        .map_err(|rejection| format!("{rejection}."))?;
    Ok(shortcut.canonical_string())
}

/// Formats a canonical global shortcut (e.g. `"CmdOrCtrl+Shift+Space"`) for display
/// on the current platform (`"⌘⇧Space"` on macOS, `"Ctrl+Shift+Space"` elsewhere).
#[must_use]
pub fn format_global_shortcut_display(canonical: &str) -> String {
    let canonical = canonical.trim();
    if canonical.is_empty() {
        return GlobalShortcut::default_quick_ask().format_for_platform(Platform::current());
    }
    // An unreadable saved value is shown as it is, so the user can recognize it.
    parse_shortcut(canonical).map_or_else(
        |_| canonical.to_owned(),
        |shortcut| shortcut.format_for_platform(Platform::current()),
    )
}
