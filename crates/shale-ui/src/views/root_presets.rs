//! Presets and the system prompt: apply, edit, duplicate, save and delete.

use gpui_kit::{Context, Window};
use shale_core::{
    AppCommand, AssistantPreset, ModelParams, NotificationLevel, PresetId, builtin_presets,
};

use crate::provider_routing::{NOTHING_CHANGED, NOTHING_SAVED};
use crate::state::AppMode;

use super::ShaleRootView;
use super::root_inputs::parse_max_tokens;

impl ShaleRootView {
    /// Applies an [`AssistantPreset`] that the user picked, synchronizes Inspector sliders & max-tokens input (#29)
    /// and saves the choice. Changes nothing until everything is loaded, and says so.
    pub fn apply_preset_and_sync(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_choice_while_loading(cx) {
            return;
        }
        self.state.pick_preset(preset);
        self.save_applied_preset(preset.id, window, cx);
    }

    /// Saves a preset that was just applied.
    fn save_applied_preset(
        &mut self,
        preset_id: PresetId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_model_param_widgets(window, cx);
        self.save_preset_pick(preset_id);
        self.refuse_undecided_provider(cx);
    }

    /// Tells the user that a preset or model cannot be chosen yet. Returns `true` in that case,
    /// and the caller must not change anything.
    pub(crate) fn refuse_choice_while_loading(&mut self, cx: &mut Context<Self>) -> bool {
        self.refuse_while_loading("Choice Not Applied", NOTHING_CHANGED, cx)
    }

    /// Refuses to save a preset that names a provider while only the built-in ones are known.
    fn refuse_preset_while_loading(&mut self, cx: &mut Context<Self>) -> bool {
        self.refuse_while_loading("Preset Not Saved", NOTHING_SAVED, cx)
    }

    fn refuse_while_loading(
        &mut self,
        title: &str,
        consequence: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(message) = self.state.loading_message(consequence) else {
            return false;
        };
        self.state
            .push_notification(NotificationLevel::Warning, title, message);
        cx.notify();
        true
    }

    /// Resets the Settings -> Presets editor form to "create new preset" mode.
    pub(crate) fn reset_preset_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_preset_id = None;
        self.preset_editor_hotkey_slot = None;
        self.preset_editor_provider = None;
        self.preset_editor_instance = None;
        self.preset_editor_reasoning_effort = None;
        self.preset_editor_tools_enabled = true;
        self.preset_editor_mcp_servers.clear();
        self.preset_editor_fallback.clear();
        self.preset_editor_fallback_provider = None;
        if let Some(inputs) = &self.preset_editor_inputs {
            inputs.name.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.desc.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.icon.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.model.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.temp.update(cx, |s, cx| s.set_value("", window, cx));
            inputs.top_p.update(cx, |s, cx| s.set_value("", window, cx));
            inputs
                .max_tokens
                .update(cx, |s, cx| s.set_value("", window, cx));
            inputs
                .fallback_model
                .update(cx, |s, cx| s.set_value("", window, cx));
            inputs
                .prompt
                .update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    /// Returns whether the user has nothing in the preset editor that could get lost.
    pub(super) fn is_preset_editor_empty(&self, cx: &Context<Self>) -> bool {
        self.editing_preset_id.is_none()
            && self.preset_editor_fallback.is_empty()
            && self.preset_editor_inputs.as_ref().is_none_or(|i| {
                [
                    &i.name,
                    &i.desc,
                    &i.icon,
                    &i.model,
                    &i.temp,
                    &i.top_p,
                    &i.max_tokens,
                    &i.fallback_model,
                ]
                .into_iter()
                .all(|input| input.read(cx).value().is_empty())
                    && i.prompt.read(cx).value().is_empty()
            })
    }

    /// Populates the Settings -> Presets editor form for editing an existing preset.
    pub(crate) fn start_edit_preset(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.fill_preset_editor(preset, window, cx);
        if let Some(inputs) = &self.preset_editor_inputs {
            inputs.name.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Shows `preset` in the preset editor without moving the keyboard focus there.
    pub(super) fn fill_preset_editor(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_preset_id = Some(preset.id);
        self.preset_editor_hotkey_slot = preset.hotkey_slot;
        self.preset_editor_provider = preset.default_provider;
        self.preset_editor_instance = preset.default_instance.clone();
        self.preset_editor_reasoning_effort = preset.default_params.reasoning_effort;
        self.preset_editor_tools_enabled = preset.default_params.tools_enabled;
        self.preset_editor_mcp_servers = preset.enabled_mcp_servers.clone();
        self.preset_editor_fallback = preset.fallback.clone();
        self.preset_editor_fallback_provider = None;
        self.ensure_preset_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset editor inputs initialized");
        inputs
            .name
            .update(cx, |s, cx| s.set_value(preset.name.clone(), window, cx));
        inputs.desc.update(cx, |s, cx| {
            s.set_value(preset.description.clone(), window, cx)
        });
        inputs
            .icon
            .update(cx, |s, cx| s.set_value(preset.icon.clone(), window, cx));
        inputs.model.update(cx, |s, cx| {
            s.set_value(preset.default_model.clone().unwrap_or_default(), window, cx)
        });
        inputs.temp.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .temperature
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.top_p.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .top_p
                    .map(|v| format!("{v:.2}"))
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.max_tokens.update(cx, |s, cx| {
            s.set_value(
                preset
                    .default_params
                    .max_tokens
                    .map(|v| v.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            )
        });
        inputs.fallback_model.update(cx, |s, cx| {
            s.set_value("", window, cx);
        });
        inputs.prompt.update(cx, |s, cx| {
            s.set_value(preset.system_prompt.clone(), window, cx)
        });
        cx.notify();
    }

    /// Duplicates an existing preset into a new custom preset and opens it for editing.
    pub(crate) fn duplicate_preset(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut copy = preset.clone();
        copy.id = PresetId::new();
        copy.name = format!("{} (Copy)", preset.name);
        copy.default_params.local_only = preset.stays_local();
        copy.hotkey_slot = None;
        self.state.presets.push(copy.clone());
        self.emit_command(AppCommand::SavePreset {
            preset: copy.clone(),
        });
        self.start_edit_preset(&copy, window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Preset duplicated",
            format!("Created copy \"{}\".", copy.name),
        );
        cx.notify();
    }

    /// Restores built-in presets to their shipped defaults without removing custom presets.
    ///
    /// The bound MCP servers and shortcuts of existing presets stay. The defaults bind no
    /// server and use slots 1 to 5, so restoring them would lift limits the user relies on
    /// and take shortcuts from other presets.
    pub(crate) fn reset_builtin_presets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let builtins = builtin_presets();
        let restored_count = builtins.len();
        for mut builtin in builtins {
            let presets = &self.state.presets;
            if let Some(current) = presets.iter().find(|p| p.id == builtin.id) {
                builtin
                    .enabled_mcp_servers
                    .clone_from(&current.enabled_mcp_servers);
                builtin.hotkey_slot = current.hotkey_slot;
            } else if presets.iter().any(|p| p.hotkey_slot == builtin.hotkey_slot) {
                // A deleted built-in returns without its shortcut if that is in use now.
                builtin.hotkey_slot = None;
            }
            self.state.store_preset(builtin.clone());
            self.emit_command(AppCommand::SavePreset { preset: builtin });
        }
        self.sync_model_param_widgets(window, cx);
        self.persist_preferences();
        self.state.push_notification(
            NotificationLevel::Success,
            "Built-in presets restored",
            format!(
                "Restored {}. Bound MCP servers and shortcuts were not changed.",
                crate::theme::count_label(
                    restored_count as u64,
                    "default preset",
                    "default presets"
                ),
            ),
        );
        cx.notify();
    }

    /// Deletes a preset. If it was active, its prompt and parameters stop applying as well.
    pub(crate) fn delete_preset(
        &mut self,
        preset_id: PresetId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.state.default_selection().preset_id == Some(preset_id);
        self.state.remove_preset(preset_id);
        if self.editing_preset_id == Some(preset_id) {
            self.editing_preset_id = None;
        }
        self.emit_command(AppCommand::DeletePreset { preset_id });
        if was_active {
            self.sync_model_param_widgets(window, cx);
            self.persist_preferences();
        }
        cx.notify();
    }

    /// Saves a new or edited custom [`AssistantPreset`] via [`AppCommand::SavePreset`].
    pub(crate) fn submit_save_custom_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_preset_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let inputs = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset editor inputs initialized");
        let name = inputs.name.read(cx).value().trim().to_owned();
        if name.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Preset name required",
                "Enter a name for the custom preset.",
            );
            cx.notify();
            return;
        }
        let desc = inputs.desc.read(cx).value().trim().to_owned();
        let icon = inputs.icon.read(cx).value().trim().to_owned();
        let model_raw = inputs.model.read(cx).value().trim().to_owned();
        let temp_raw = inputs.temp.read(cx).value().trim().to_owned();
        let temp = if temp_raw.is_empty() {
            None
        } else {
            match temp_raw
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && (0.0..=2.0).contains(v))
            {
                Some(v) => Some(v),
                None => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid temperature",
                        "Temperature must be a number between 0.0 and 2.0 (or leave blank).",
                    );
                    cx.notify();
                    return;
                }
            }
        };
        let top_p_raw = inputs.top_p.read(cx).value().trim().to_owned();
        let top_p = if top_p_raw.is_empty() {
            None
        } else {
            match top_p_raw
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
            {
                Some(v) => Some(v),
                None => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid top-p",
                        "Top-p must be a number between 0.0 and 1.0 (or leave blank).",
                    );
                    cx.notify();
                    return;
                }
            }
        };
        let max_tokens_raw = inputs.max_tokens.read(cx).value().trim().to_owned();
        let Some(max_tokens) = parse_max_tokens(&max_tokens_raw) else {
            self.warn_invalid_max_tokens(cx);
            return;
        };
        let prompt = inputs.prompt.read(cx).value().trim().to_owned();

        if self.preset_editor_provider.is_some() && self.refuse_preset_while_loading(cx) {
            return;
        }
        let is_editing = self.editing_preset_id.is_some();
        let preset_id = self.editing_preset_id.unwrap_or_default();
        let default_params = ModelParams {
            temperature: temp,
            top_p,
            max_tokens,
            reasoning_effort: self.preset_editor_reasoning_effort,
            system_prompt: None,
            tools_enabled: self.preset_editor_tools_enabled,
            // The form does not show this. A copy of "Local Private" keeps it.
            local_only: self
                .state
                .presets
                .iter()
                .any(|p| p.id == preset_id && p.default_params.local_only),
        };
        let mut preset = AssistantPreset {
            id: preset_id,
            name: name.clone(),
            description: if desc.is_empty() {
                "Custom preset".into()
            } else {
                desc
            },
            icon: if icon.is_empty() { "bot".into() } else { icon },
            system_prompt: prompt,
            default_provider: self.preset_editor_provider,
            default_instance: self.preset_editor_instance.clone(),
            default_model: (!model_raw.is_empty()).then_some(model_raw),
            default_params,
            enabled_mcp_servers: self.preset_editor_mcp_servers.clone(),
            fallback: self.preset_editor_fallback.clone(),
            hotkey_slot: self.preset_editor_hotkey_slot,
        };
        // The new provider can end the promise.
        preset.default_params.local_only &= preset.stays_local();

        self.state.note_edited_preset(&preset);
        self.state.submitted_presets.push(preset.clone());
        self.state.store_preset(preset.clone());
        self.emit_command(AppCommand::SavePreset { preset });
        if self.state.active_preset_id == Some(preset_id) {
            self.sync_model_param_widgets(window, cx);
        }
        // The open chat can have another preset than new chats.
        if self.state.default_selection().preset_id == Some(preset_id) {
            self.persist_preferences();
        }
        self.reset_preset_editor(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            if is_editing {
                "Preset updated"
            } else {
                "Preset saved"
            },
            format!("Saved preset \"{name}\"."),
        );
        cx.notify();
    }

    /// Appends the selected fallback provider card and model ID to the preset editor list.
    pub(crate) fn add_preset_fallback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider_id) = self.preset_editor_fallback_provider else {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Fallback provider required",
                "Choose a provider card before adding a fallback model.",
            );
            cx.notify();
            return;
        };
        self.ensure_preset_editor_inputs(window, cx);
        #[expect(clippy::expect_used, reason = "the call above creates it")]
        let model_input = self
            .preset_editor_inputs
            .as_ref()
            .expect("preset editor inputs initialized")
            .fallback_model
            .clone();
        let model_id = model_input.read(cx).value().trim().to_owned();
        if model_id.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Fallback model required",
                "Enter a backup model ID to add to the fallback list.",
            );
            cx.notify();
            return;
        }
        let is_same_as_primary = self
            .preset_editor_instance
            .as_ref()
            .is_some_and(|primary| primary.provider_id == provider_id)
            && self
                .preset_editor_inputs
                .as_ref()
                .is_some_and(|inputs| inputs.model.read(cx).value().trim() == model_id);
        if is_same_as_primary {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Duplicate primary target",
                "Fallback target cannot be the same provider and model as the primary.",
            );
            cx.notify();
            return;
        }
        let entry = (provider_id, model_id);
        if self.preset_editor_fallback.contains(&entry) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Fallback already listed",
                "That provider and model pair is already in the fallback list.",
            );
            cx.notify();
            return;
        }
        self.preset_editor_fallback.push(entry);
        model_input.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    /// Toggles the inline Inspector System Prompt editor (expanding Inspector if collapsed).
    pub(crate) fn toggle_system_prompt_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.mode != AppMode::Chat {
            self.state.mode = AppMode::Chat;
        }
        let will_open =
            !self.state.inspector_system_prompt_open || self.effective_inspector_collapsed(window);
        if will_open {
            self.state.inspector_collapsed = false;
            self.state.artifact_pane.restore_inspector_on_close = false;
            self.state.inspector_user_pinned_open = true;
            self.state.inspector_tab = crate::state::InspectorTab::Overview;
            self.state.inspector_system_prompt_open = true;
            self.ensure_max_tokens_input(window, cx);
            let sys_input = self.ensure_inspector_system_prompt_input(window, cx);
            self.sync_model_param_widgets(window, cx);
            sys_input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.sync_system_prompt_from_editor(cx);
            self.send_preference_changes();
            self.state.inspector_system_prompt_open = false;
        }
        cx.notify();
    }

    /// Resets the active thread's system prompt back to the active preset's default.
    pub(crate) fn reset_system_prompt_to_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preset_prompt = self
            .state
            .active_preset()
            .map(|p| p.system_prompt.clone())
            .filter(|s| !s.trim().is_empty());
        self.change_preference(
            shale_core::PreferenceChange::SystemPrompt(preset_prompt),
            cx,
        );
        self.sync_model_param_widgets(window, cx);
        self.state.push_notification(
            NotificationLevel::Info,
            "System prompt reset",
            "Restored active preset system prompt.",
        );
        cx.notify();
    }

    /// Saves the active inline system prompt as a new custom [`AssistantPreset`].
    pub(crate) fn save_system_prompt_as_new_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sys_input = self.ensure_inspector_system_prompt_input(window, cx);
        let prompt = sys_input.read(cx).value().trim().to_owned();
        if prompt.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "System prompt empty",
                "Enter system prompt instructions before saving as a preset.",
            );
            cx.notify();
            return;
        }
        if self.refuse_preset_while_loading(cx) {
            return;
        }
        let base_name = self
            .state
            .nameable_preset()
            .map(|p| format!("{} (Custom)", p.name))
            .unwrap_or_else(|| "Custom preset".into());
        let preset = AssistantPreset {
            id: PresetId::new(),
            name: base_name.clone(),
            description: "Created from inline Inspector system prompt".into(),
            icon: "sparkles".into(),
            system_prompt: prompt,
            default_provider: Some(self.state.active_provider),
            default_instance: self.state.active_instance(),
            default_model: Some(self.state.active_model_id.clone()),
            default_params: self.state.model_params.clone(),
            // An empty list would give the copy the tools of every server.
            enabled_mcp_servers: self
                .state
                .active_preset()
                .map(|p| p.enabled_mcp_servers.clone())
                .unwrap_or_default(),
            fallback: self
                .state
                .active_preset()
                .map(|p| p.fallback.clone())
                .unwrap_or_default(),
            hotkey_slot: None,
        };
        let pid = preset.id;
        self.state.presets.push(preset.clone());
        self.state.adopt_saved_preset(&preset);
        self.emit_command(AppCommand::SavePreset { preset });
        self.save_preset_pick(pid);
        self.sync_model_param_widgets(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Saved as new preset",
            format!("Created and activated \"{base_name}\"."),
        );
        cx.notify();
    }

    pub(super) fn select_preset_hotkey(
        &mut self,
        slot: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refuse_choice_while_loading(cx) {
            return;
        }
        if let Some(preset_id) = self.state.select_preset_slot(slot) {
            self.save_applied_preset(preset_id, window, cx);
            cx.notify();
        }
    }
}
