//! Form submission handlers for sidebar folders, renames, knowledge RAG, imports, presets, and prompts.

use gpui_kit::{Context, Window};
use shale_core::{
    AppCommand, AssistantPreset, Folder, ModelParams, NotificationLevel, PresetId, PromptCategory,
    PromptImportMode, PromptTemplate, builtin_presets,
};

use crate::state::AppMode;

use super::ShaleRootView;

impl ShaleRootView {
    /// Creates a new sidebar folder from `new_folder_input` via [`AppCommand::CreateFolder`].
    pub(crate) fn submit_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_folder_input.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.new_folder_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.state.creating_folder = false;
        let next_order = self
            .state
            .folders
            .iter()
            .map(|f| f.sort_order)
            .max()
            .map_or(0, |m| m.saturating_add(1));
        self.state
            .folders
            .push(Folder::new(name.clone(), next_order));
        self.state.bump_sidebar_generation();
        self.emit_command(AppCommand::CreateFolder { name });
        cx.notify();
    }

    /// Commits an inline rename for either a sidebar folder or conversation.
    pub(crate) fn submit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let new_title = self.rename_input.read(cx).value().trim().to_owned();
        if new_title.is_empty() {
            self.state.renaming_folder_id = None;
            self.state.renaming_conversation_id = None;
            cx.notify();
            return;
        }
        self.rename_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        if let Some(folder_id) = self.state.renaming_folder_id.take() {
            if let Some(folder) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                folder.name = new_title.clone();
            }
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameFolder {
                folder_id,
                name: new_title,
            });
        } else if let Some(conversation_id) = self.state.renaming_conversation_id.take() {
            if let Some(conv) = self
                .state
                .conversations
                .iter_mut()
                .find(|c| c.id == conversation_id)
            {
                conv.title = new_title.clone();
            }
            if let Some(tree) = &mut self.state.active_tree
                && tree.conversation().id == conversation_id
            {
                tree.conversation_mut().title = new_title.clone();
            }
            self.state.active_thread_menu_id = None;
            self.state.bump_sidebar_generation();
            self.emit_command(AppCommand::RenameConversation {
                conversation_id,
                title: new_title,
            });
        }
        cx.notify();
    }

    /// Emits [`AppCommand::AddKnowledgeFolder`] for the path typed in `knowledge_folder_input`.
    pub(crate) fn submit_add_knowledge_folder(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self
            .knowledge_folder_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Folder path required",
                "Enter a local directory path to index for RAG.",
            );
            cx.notify();
            return;
        }
        self.knowledge_folder_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::AddKnowledgeFolder { path: path.clone() });
        self.state.push_notification(
            NotificationLevel::Info,
            "Indexing knowledge folder",
            format!("Queued {path} for local knowledge indexing."),
        );
        cx.notify();
    }

    /// Saves the optional semantic embedding endpoint and model inputs to persisted preferences.
    pub(crate) fn save_knowledge_embedding_settings(&mut self, cx: &mut Context<Self>) {
        let endpoint = self
            .knowledge_embed_endpoint_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let model = self
            .knowledge_embed_model_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        self.state.knowledge_embeddings.endpoint_url = endpoint;
        self.state.knowledge_embeddings.model = model;
        self.state.knowledge_embeddings.sanitize();
        self.persist_preferences();
        self.state.push_notification(
            NotificationLevel::Success,
            "Knowledge embedding settings saved",
            if self.state.knowledge_embeddings.is_configured() {
                format!(
                    "Semantic embeddings configured ({}). Reindex folders to populate semantic vectors.",
                    self.state.knowledge_embeddings.model
                )
            } else {
                "Using built-in lexical BM25 + hashed feature-vector retrieval.".into()
            },
        );
        cx.notify();
    }

    /// Emits [`AppCommand::ImportAuto`] for universal 8-format chat archive migration.
    pub(crate) fn submit_import_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source_path = self.import_path_input.read(cx).value().trim().to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import path required",
                "Enter the path to a ChatGPT, Claude, Cherry Studio, Chatbox, Open WebUI, Shale JSON, Markdown, or JSONL export.",
            );
            cx.notify();
            return;
        }
        self.import_path_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportAuto { source_path });
        cx.notify();
    }

    /// Emits [`AppCommand::ImportExternalConfig`] for Claude Desktop / Cursor / VS Code / Zed / Continue configs.
    pub(crate) fn submit_import_external_config(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source_path = self
            .external_config_path_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if source_path.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Config path required",
                "Enter the path to a Claude Desktop, Cursor, VS Code, Zed, or Continue JSON config.",
            );
            cx.notify();
            return;
        }
        self.external_config_path_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.emit_command(AppCommand::ImportExternalConfig { source_path });
        cx.notify();
    }

    /// Resets the Settings -> Presets editor form to "create new preset" mode.
    pub(crate) fn reset_preset_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_preset_id = None;
        self.preset_editor_hotkey_slot = None;
        self.preset_editor_provider = None;
        self.preset_editor_reasoning_effort = None;
        self.preset_editor_mcp_servers.clear();
        self.new_preset_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_desc_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_icon_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_model_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_temp_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_top_p_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_max_tokens_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.new_preset_prompt_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    /// Populates the Settings -> Presets editor form for editing an existing preset.
    pub(crate) fn start_edit_preset(
        &mut self,
        preset: &AssistantPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_preset_id = Some(preset.id);
        self.preset_editor_hotkey_slot = preset.hotkey_slot;
        self.preset_editor_provider = preset.default_provider;
        self.preset_editor_reasoning_effort = preset.default_params.reasoning_effort;
        self.preset_editor_mcp_servers = preset.enabled_mcp_servers.clone();
        self.new_preset_name_input
            .update(cx, |s, cx| s.set_value(preset.name.clone(), window, cx));
        self.new_preset_desc_input.update(cx, |s, cx| {
            s.set_value(preset.description.clone(), window, cx)
        });
        self.new_preset_icon_input
            .update(cx, |s, cx| s.set_value(preset.icon.clone(), window, cx));
        self.new_preset_model_input.update(cx, |s, cx| {
            s.set_value(preset.default_model.clone().unwrap_or_default(), window, cx)
        });
        self.new_preset_temp_input.update(cx, |s, cx| {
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
        self.new_preset_top_p_input.update(cx, |s, cx| {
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
        self.new_preset_max_tokens_input.update(cx, |s, cx| {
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
        self.new_preset_prompt_input.update(cx, |s, cx| {
            s.set_value(preset.system_prompt.clone(), window, cx)
        });
        self.new_preset_name_input
            .update(cx, |s, cx| s.focus(window, cx));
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
    pub(crate) fn reset_builtin_presets(&mut self, cx: &mut Context<Self>) {
        let builtins = builtin_presets();
        for builtin in &builtins {
            if let Some(existing) = self.state.presets.iter_mut().find(|p| p.id == builtin.id) {
                *existing = builtin.clone();
            } else {
                self.state.presets.push(builtin.clone());
            }
            self.emit_command(AppCommand::SavePreset {
                preset: builtin.clone(),
            });
        }
        self.state.push_notification(
            NotificationLevel::Success,
            "Built-in presets restored",
            format!("Restored {} default presets.", builtins.len()),
        );
        cx.notify();
    }

    /// Saves a new or edited custom [`AssistantPreset`] via [`AppCommand::SavePreset`].
    pub(crate) fn submit_save_custom_preset(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .new_preset_name_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if name.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Preset name required",
                "Enter a name for the custom preset.",
            );
            cx.notify();
            return;
        }
        let desc = self
            .new_preset_desc_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let icon = self
            .new_preset_icon_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let model_raw = self
            .new_preset_model_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let temp_raw = self
            .new_preset_temp_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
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
        let top_p_raw = self
            .new_preset_top_p_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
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
        let max_tokens_raw = self
            .new_preset_max_tokens_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        let max_tokens = if max_tokens_raw.is_empty() {
            None
        } else {
            match max_tokens_raw.parse::<u32>().ok().filter(|v| *v > 0) {
                Some(v) => Some(v),
                None => {
                    self.state.push_notification(
                        NotificationLevel::Warning,
                        "Invalid max tokens",
                        "Max tokens must be a positive integer (or leave blank).",
                    );
                    cx.notify();
                    return;
                }
            }
        };
        let prompt = self
            .new_preset_prompt_input
            .read(cx)
            .value()
            .trim()
            .to_owned();

        let is_editing = self.editing_preset_id.is_some();
        let preset_id = self.editing_preset_id.unwrap_or_default();
        let default_params = ModelParams {
            temperature: temp,
            top_p,
            max_tokens,
            reasoning_effort: self.preset_editor_reasoning_effort,
            system_prompt: None,
        };
        let preset = AssistantPreset {
            id: preset_id,
            name: name.clone(),
            description: if desc.is_empty() {
                "Custom assistant persona".into()
            } else {
                desc
            },
            icon: if icon.is_empty() { "bot".into() } else { icon },
            system_prompt: prompt,
            default_provider: self.preset_editor_provider,
            default_model: (!model_raw.is_empty()).then_some(model_raw),
            default_params,
            enabled_mcp_servers: self.preset_editor_mcp_servers.clone(),
            hotkey_slot: self.preset_editor_hotkey_slot,
        };

        if let Some(existing) = self.state.presets.iter_mut().find(|p| p.id == preset_id) {
            *existing = preset.clone();
        } else {
            self.state.presets.push(preset.clone());
        }
        self.emit_command(AppCommand::SavePreset { preset });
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
            self.state.inspector_user_pinned_open = true;
            self.state.inspector_system_prompt_open = true;
            self.sync_model_param_widgets(window, cx);
            self.inspector_system_prompt_input
                .update(cx, |s, cx| s.focus(window, cx));
        } else {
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
        self.state.model_params.system_prompt = preset_prompt;
        self.sync_model_param_widgets(window, cx);
        self.persist_preferences();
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
        let prompt = self
            .inspector_system_prompt_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if prompt.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "System prompt empty",
                "Enter system prompt instructions before saving as a preset.",
            );
            cx.notify();
            return;
        }
        let base_name = self
            .state
            .active_preset()
            .map(|p| format!("{} (Custom)", p.name))
            .unwrap_or_else(|| "Custom System Preset".into());
        let preset = AssistantPreset {
            id: PresetId::new(),
            name: base_name.clone(),
            description: "Created from inline Inspector system prompt".into(),
            icon: "sparkles".into(),
            system_prompt: prompt,
            default_provider: Some(self.state.active_provider),
            default_model: Some(self.state.active_model_id.clone()),
            default_params: self.state.model_params.clone(),
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: None,
        };
        let pid = preset.id;
        self.state.presets.push(preset.clone());
        self.state.active_preset_id = Some(pid);
        self.emit_command(AppCommand::SavePreset { preset });
        self.emit_command(AppCommand::SelectPreset { preset_id: pid });
        self.sync_model_param_widgets(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Saved as new preset",
            format!("Created and activated \"{base_name}\"."),
        );
        cx.notify();
    }

    /// Resets the Settings -> Prompts editor form to "create new prompt template" mode.
    pub(crate) fn reset_prompt_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_prompt_id = None;
        self.prompt_editor_category = PromptCategory::Custom;
        self.prompt_editor_is_global = true;
        self.prompt_cmd_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.prompt_title_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.prompt_desc_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.prompt_body_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    /// Loads an existing [`PromptTemplate`] into the Settings -> Prompts editor form.
    pub(crate) fn start_edit_prompt(
        &mut self,
        tpl: &PromptTemplate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_prompt_id = Some(tpl.id.clone());
        self.prompt_editor_category = tpl.category;
        self.prompt_editor_is_global = tpl.is_global;
        self.prompt_cmd_input
            .update(cx, |s, cx| s.set_value(tpl.command.clone(), window, cx));
        self.prompt_title_input
            .update(cx, |s, cx| s.set_value(tpl.title.clone(), window, cx));
        self.prompt_desc_input
            .update(cx, |s, cx| s.set_value(tpl.description.clone(), window, cx));
        self.prompt_body_input
            .update(cx, |s, cx| s.set_value(tpl.body.clone(), window, cx));
        self.prompt_title_input
            .update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Validates and saves the current Settings -> Prompts editor form via [`AppCommand::SavePromptTemplate`].
    pub(crate) fn submit_save_prompt_template(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cmd = self.prompt_cmd_input.read(cx).value().trim().to_owned();
        let title = self.prompt_title_input.read(cx).value().trim().to_owned();
        let desc = self.prompt_desc_input.read(cx).value().trim().to_owned();
        let body = self.prompt_body_input.read(cx).value().trim().to_owned();

        let mut tpl = PromptTemplate::new(cmd, title, body);
        if let Some(ref existing_id) = self.editing_prompt_id {
            tpl.id = existing_id.clone();
            if let Some(prev) = self
                .state
                .prompt_library
                .all()
                .iter()
                .find(|t| &t.id == existing_id)
            {
                tpl.use_count = prev.use_count;
                tpl.is_builtin = prev.is_builtin;
                tpl.tags = prev.tags.clone();
            }
        } else {
            if self.state.prompt_library.get(&tpl.command).is_some() {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Duplicate slash command",
                    format!(
                        "{} is already in use. Edit the existing template or choose a different command.",
                        tpl.command
                    ),
                );
                cx.notify();
                return;
            }
            tpl.id = self
                .state
                .prompt_library
                .allocate_unique_id("custom", tpl.slug(), None);
        }
        tpl.description = desc;
        tpl.category = self.prompt_editor_category;
        tpl.is_global = self.prompt_editor_is_global;

        if let Err(err) = tpl.validate() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        let saved_cmd = tpl.command.clone();
        if let Err(err) = self.state.prompt_library.upsert(tpl.clone()) {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Invalid prompt template",
                err.to_string(),
            );
            cx.notify();
            return;
        }
        self.emit_command(AppCommand::SavePromptTemplate { template: tpl });
        self.reset_prompt_editor(window, cx);
        self.state.push_notification(
            NotificationLevel::Success,
            "Prompt template saved",
            format!("Saved {saved_cmd} to prompt library."),
        );
        cx.notify();
    }

    /// Exports the current prompt library to JSON in the Settings -> Prompts IO textarea and clipboard.
    pub(crate) fn export_prompts_to_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.prompt_library.export_json() {
            Ok(json) => {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(json.clone()));
                self.prompt_json_io_input
                    .update(cx, |s, cx| s.set_value(json, window, cx));
                self.state.push_notification(
                    NotificationLevel::Success,
                    "Prompt library exported",
                    "Versioned JSON copied to clipboard and shown below.",
                );
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Export failed",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }

    /// Imports prompt templates from the Settings -> Prompts IO textarea via [`AppCommand::ImportPromptTemplates`].
    pub(crate) fn import_prompts_from_json(
        &mut self,
        mode: PromptImportMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let raw = self.prompt_json_io_input.read(cx).value().trim().to_owned();
        if raw.is_empty() {
            self.state.push_notification(
                NotificationLevel::Warning,
                "Import JSON required",
                "Paste a PromptLibraryExport JSON payload before importing.",
            );
            cx.notify();
            return;
        }
        match self.state.prompt_library.import_json(&raw, mode) {
            Ok(_report) => {
                // Engine emits the authoritative "Prompt Library Imported" toast after SQLite persistence.
                self.emit_command(AppCommand::ImportPromptTemplates { json: raw, mode });
                self.prompt_json_io_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
            }
            Err(err) => {
                self.state.push_notification(
                    NotificationLevel::Error,
                    "Invalid prompt JSON",
                    err.to_string(),
                );
            }
        }
        cx.notify();
    }
}
