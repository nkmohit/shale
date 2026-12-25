//! Presets, and the model, parameters and prompt that a window has chosen.

use crate::fallback::StandIn;
use shale_core::{
    ActivePreset, AppPreferences, AssistantPreset, ModelParams, NotificationLevel, PresetId,
    PromptSource, ProviderId, ProviderKind,
};

use super::ShaleUiState;
use super::types::{DeleteTarget, PendingDelete};

/// Provider, model and parameters that a window starts new chats with.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ChatSettings {
    pub(super) provider_id: Option<ProviderId>,
    pub(super) provider_id_is_exact: bool,
    pub(super) model_was_picked: bool,
    pub(super) scanned_url: Option<String>,
    pub(super) provider: ProviderKind,
    pub(super) model_id: String,
    pub(super) is_stand_in: bool,
    pub(super) params: ModelParams,
}

impl ChatSettings {
    pub(super) fn stored(preferences: &AppPreferences) -> Self {
        Self {
            provider_id: preferences.active_provider_id,
            provider_id_is_exact: preferences.active_provider_id_is_exact,
            model_was_picked: preferences.active_model_was_picked,
            scanned_url: preferences.active_scanned_url.clone(),
            provider: preferences.active_provider,
            model_id: preferences.active_model_id.clone(),
            is_stand_in: preferences.active_model_is_stand_in,
            params: preferences.model_params.clone(),
        }
    }
}

impl ShaleUiState {
    /// Returns the currently selected assistant preset, if any.
    #[must_use]
    pub fn active_preset(&self) -> Option<&AssistantPreset> {
        let id = self.active_preset_id?;
        self.presets.iter().find(|p| p.id == id)
    }

    /// The active preset as commands name it. Until the stored presets arrive, the ones shown
    /// are only the built-in list.
    #[must_use]
    pub fn active_preset_for_command(&self) -> ActivePreset {
        self.preset_for_command(self.active_preset_id)
    }

    /// Names the preset `id` in a command. "No preset" lifts the limit on MCP servers, so it is
    /// said only when it is known.
    pub(crate) fn preset_for_command(&self, id: Option<PresetId>) -> ActivePreset {
        // An open chat names its own preset, whatever is loaded.
        if !self.presets_loaded && self.workspace_selection.is_none() {
            return ActivePreset::Unknown;
        }
        id.map_or(ActivePreset::None, ActivePreset::Id)
    }

    /// Whether the open chat or the active preset is local only, so speech and message text
    /// must not go to a hosted audio service.
    #[must_use]
    pub fn local_network_only(&self) -> bool {
        self.model_params.local_only
            || self
                .active_preset()
                .is_some_and(|preset| preset.is_local_only() || preset.stays_local())
    }

    /// What this window starts new chats with. An open chat has its own model and parameters.
    pub(super) fn chat_settings(&self) -> ChatSettings {
        let default = self.default_selection();
        ChatSettings {
            provider_id: default.provider_id,
            provider_id_is_exact: default.provider_id_is_exact,
            model_was_picked: default.model_was_picked,
            scanned_url: default.scanned_url,
            provider: default.provider,
            model_id: default.model_id,
            is_stand_in: self.default_stand_in != StandIn::No,
            params: default.params,
        }
    }

    /// Records that the user chose the default for new chats here, so that the next save makes it
    /// the default of new windows too, even if it is what this window had before.
    pub(crate) fn note_default_was_chosen(&mut self) {
        self.saved_chat_settings = None;
    }

    /// Runs a change of the default for new chats that the user did not make, such as a repair.
    /// It is saved only if no other window has chosen a default since.
    pub(crate) fn without_choice<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        let is_unchanged = self.saved_chat_settings.as_ref() == Some(&self.chat_settings());
        let is_shared = self.saved_chat_settings == self.default_chat_settings;
        let result = change(self);
        if is_unchanged {
            self.saved_chat_settings = Some(self.chat_settings());
            if is_shared {
                self.default_chat_settings = self.saved_chat_settings.clone();
            }
        }
        result
    }

    /// Activates a preset by 1-based hotkey slot (`1..=9`), returning its [`PresetId`].
    pub fn select_preset_slot(&mut self, slot: u8) -> Option<PresetId> {
        if !self.is_everything_loaded() {
            return None;
        }
        let preset = self
            .presets
            .iter()
            .find(|p| p.hotkey_slot == Some(slot))
            .cloned()?;
        self.pick_preset(&preset);
        Some(preset.id)
    }

    /// Stores a new or edited preset. An edit of the preset for new chats takes effect at once.
    /// An open chat keeps the parameters it has. The preset's hotkey slot is taken from any other
    /// preset, as the engine does on save.
    pub fn store_preset(&mut self, preset: AssistantPreset) {
        if let Some(slot) = preset.hotkey_slot {
            for other in &mut self.presets {
                if other.id != preset.id && other.hotkey_slot == Some(slot) {
                    other.hotkey_slot = None;
                }
            }
        }
        let Some(stored) = self.presets.iter_mut().find(|p| p.id == preset.id) else {
            self.presets.push(preset);
            return;
        };
        let previous = std::mem::replace(stored, preset.clone());
        self.with_default_selection(|state| {
            if state.active_preset_id == Some(preset.id) {
                state.reapply_edited_preset(&previous, &preset);
            }
        });
        self.sync_quick_ask_model();
    }

    /// Removes a preset. If new chats used it, they use none afterwards, and its prompt and
    /// parameters are no longer sent. A notice tells the user when that also ends a limit on MCP
    /// servers. An open chat keeps the prompt of the preset, and the engine keeps its limit.
    pub fn remove_preset(&mut self, preset_id: PresetId) {
        let Some(index) = self.presets.iter().position(|p| p.id == preset_id) else {
            return;
        };
        let removed = self.presets.remove(index);
        let was_default = self.with_default_selection(|state| {
            let was_default = state.active_preset_id == Some(preset_id);
            if was_default {
                state.active_preset_id = None;
                state.replace_preset_params(&removed.applied_params(), &ModelParams::default());
            }
            was_default
        });
        if was_default && !removed.enabled_mcp_servers.is_empty() {
            self.push_notification(
                NotificationLevel::Warning,
                "MCP server limit ended",
                format!(
                    "The deleted preset \"{}\" limited which MCP servers chats could use. New chats can now use every enabled server. To limit them again, select a preset with bound servers.",
                    removed.name
                ),
            );
        }
        self.refresh_conversation_selection();
        self.sync_quick_ask_model();
    }

    /// Moves the live model and parameters from one version of the active preset to the next.
    /// Values the user changed since selecting the preset stay as they are.
    fn reapply_edited_preset(&mut self, previous: &AssistantPreset, edited: &AssistantPreset) {
        let live = self.active_selection();
        let model_edited = previous.default_provider != edited.default_provider
            || previous.default_model != edited.default_model
            || previous.default_instance != edited.default_instance;
        let model_overridden = live.model_was_picked
            || live.scanned_url.is_some()
            || previous
                .default_provider
                .is_some_and(|provider| provider != live.provider)
            || previous
                .default_model
                .as_ref()
                .is_some_and(|model| *model != live.model_id);
        if model_edited && !model_overridden {
            let params = live.params.clone();
            let mut selection = self.with_preset(live, edited);
            selection.params = params;
            self.put_selection(selection);
        }
        let (before, after) = (previous.applied_params(), edited.applied_params());
        if !model_overridden && self.model_params.local_only == before.local_only {
            self.model_params.local_only = after.local_only;
        }
        self.replace_preset_params(&before, &after);
    }

    /// Replaces each live parameter that still has its value from `previous` with `next`.
    /// [`ModelParams::local_only`] is a promise and not a value that a preset can take back.
    fn replace_preset_params(&mut self, previous: &ModelParams, next: &ModelParams) {
        let live = &mut self.model_params;
        if live.temperature == previous.temperature {
            live.temperature = next.temperature;
        }
        if live.top_p == previous.top_p {
            live.top_p = next.top_p;
        }
        if live.max_tokens == previous.max_tokens {
            live.max_tokens = next.max_tokens;
        }
        if live.reasoning_effort == previous.reasoning_effort {
            live.reasoning_effort = next.reasoning_effort;
        }
        if live.tools_enabled == previous.tools_enabled {
            live.tools_enabled = next.tools_enabled;
        }
        let trimmed = |prompt: &Option<String>| prompt.as_deref().unwrap_or("").trim().to_owned();
        if trimmed(&live.system_prompt) == trimmed(&previous.system_prompt) {
            live.system_prompt.clone_from(&next.system_prompt);
        }
        // An edit that is still waiting to be saved is void once the preset replaced it.
        let live = AppPreferences {
            show_timestamps: self.show_timestamps,
            model_params: self.model_params.clone(),
            ..AppPreferences::default()
        };
        self.unconfirmed_preferences
            .retain(|pending| pending.change.is_applied_in(&live));
    }

    /// Takes over the stored presets, including edits and deletions made in another window.
    /// Returns whether the preferences must be saved, because the provider of the default was
    /// corrected.
    pub(super) fn replace_presets(
        &mut self,
        presets: Vec<AssistantPreset>,
        active_preset_id: Option<PresetId>,
    ) -> bool {
        // The first list only replaces the built-in presets. After that, a change comes from the
        // preset editor of another window.
        let first = !std::mem::replace(&mut self.presets_loaded, true);
        self.submitted_presets.retain(|p| !presets.contains(p));
        // The event carries the default for new windows, not the preset of an open chat.
        let previous_id = self.default_selection().preset_id;
        let persist = self.without_choice(|state| {
            if !first {
                state.with_default_selection(|state| state.note_stored_presets(&presets));
                let previous = previous_id.and_then(|id| state.preset(id)).cloned();
                if let Some(previous) = previous {
                    match presets.iter().find(|p| p.id == previous.id) {
                        Some(stored) if *stored != previous => {
                            state.with_default_selection(|state| {
                                state.reapply_edited_preset(&previous, stored);
                            });
                        }
                        Some(_) => {}
                        None => state.remove_preset(previous.id),
                    }
                }
            }
            state.presets = presets;
            state.with_default_selection(|state| {
                if (first || !state.multi_window_scoped)
                    && state.active_preset_id != active_preset_id
                {
                    if std::mem::take(&mut state.local_promise_was_adopted) {
                        state.model_params.local_only = false;
                    }
                    state.forget_choices_of_previous_preset(active_preset_id);
                    state.active_preset_id = active_preset_id;
                }
                state.repair_active_provider_id()
            })
        });
        // Another window may remove the preset while this dialog is still open.
        if matches!(
            &self.pending_delete,
            Some(PendingDelete {
                target: DeleteTarget::Preset { preset_id },
                ..
            }) if !self.submitted_presets.iter().any(|p| p.id == *preset_id)
                && !self.presets.iter().any(|p| p.id == *preset_id)
        ) {
            self.pending_delete = None;
        }
        self.without_choice(Self::adopt_local_promise_of_default);
        self.refresh_conversation_selection();
        self.sync_active_model();
        self.sync_default_arena_slots();
        persist
    }

    /// Returns `(scope_chip_label, is_custom_override)` for the active thread's effective system prompt.
    #[must_use]
    pub fn system_prompt_scope_label(&self) -> (String, bool) {
        let active_prompt = self
            .model_params
            .system_prompt
            .as_deref()
            .unwrap_or("")
            .trim();
        if self.next_turn_instructions().source == PromptSource::Folder
            && let Some(preset) = self.active_preset()
        {
            return (format!("{} from the folder", preset.name), false);
        }
        if let Some(preset) = self.nameable_preset() {
            let preset_prompt = preset.system_prompt.trim();
            if active_prompt.is_empty() || active_prompt == preset_prompt {
                return (format!("Inherited from {}", preset.name), false);
            }
            return ("Custom override".to_owned(), true);
        }
        if active_prompt.is_empty() {
            ("Default".to_owned(), false)
        } else {
            ("Custom override".to_owned(), true)
        }
    }
}

/// Shortens verbose preset titles into crisp, un-truncated labels for the sticky composer pill.
#[must_use]
pub fn short_preset_label(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed {
        "General Assistant" | "General" => "General".into(),
        "Rust & Systems Engineer" => "Systems".into(),
        "Code Reviewer" => "Reviewer".into(),
        "Technical Writer" => "Writer".into(),
        "Research Analyst" => "Research".into(),
        other if other.chars().count() <= 14 => other.to_owned(),
        other => {
            if let Some(first_word) = other.split_whitespace().next()
                && first_word.chars().count() >= 4
                && first_word.chars().count() <= 14
            {
                first_word.to_owned()
            } else {
                let prefix: String = other.chars().take(12).collect();
                format!("{prefix}…")
            }
        }
    }
}

/// Summarizes request parameters on one line, listing only the values that are set.
#[must_use]
pub fn describe_model_params(params: &ModelParams) -> String {
    let mut parts = Vec::new();
    if let Some(temperature) = params.temperature {
        parts.push(format!("temp {temperature:.2}"));
    }
    if let Some(top_p) = params.top_p {
        parts.push(format!("top-p {top_p:.2}"));
    }
    if let Some(max_tokens) = params.max_tokens {
        parts.push(format!("max {max_tokens} tok"));
    }
    if let Some(effort) = params.reasoning_effort {
        parts.push(format!("{effort} reasoning"));
    }
    if params
        .system_prompt
        .as_deref()
        .is_none_or(|prompt| prompt.trim().is_empty())
    {
        parts.push("no system prompt".to_owned());
    }
    if parts.is_empty() {
        "provider defaults".to_owned()
    } else {
        parts.join(" · ")
    }
}
