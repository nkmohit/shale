//! Folder instructions and default presets in the open chat.
//!
//! Every chat has its own selection, see [`crate::selection`]. In a chat with a preset from its
//! folder, that preset decides until the user picks something. What is picked there stays in the
//! chat: other chats, Quick Ask and saved preferences never pick it up.

use shale_core::{
    AssistantPreset, Conversation, ConversationId, CoreEvent, FolderContext, FolderId,
    FolderSettings, FolderSetup, ImportedSetupOffer, InstructionLayers, LOCAL_PRIVATE_PRESET_ID,
    PresetId, ProviderId, ResolvedInstructions, folder_setup, resolve_instructions,
    truncate_conversation_title,
};

use crate::selection::ChatSelection;
use crate::state::{CoreEventEffect, PendingSend, ShaleUiState};

/// Folder whose instructions and default preset are being edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEditor {
    pub folder_id: FolderId,
    pub default_preset_id: Option<PresetId>,
    /// The folder's settings that the edits are based on.
    pub(crate) loaded: FolderSettings,
    /// Save request that the engine has not answered yet, with the settings it contains.
    pub(crate) saving: Option<(u64, FolderSettings)>,
    /// A save was refused, because another window had changed the folder. `loaded` holds
    /// its settings, so the next save replaces them.
    pub(crate) changed_elsewhere: bool,
    /// Escape was pressed with unsaved changes, and the dialog asks what to do with them.
    pub(crate) confirms_discard: bool,
}

/// What a button next to the folder line does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderSetupAction {
    /// Takes over the current setup of the folder.
    UseCurrent,
    /// Takes over the setup of the folder for the first time.
    UseFolder,
    /// Starts using the copy that came with an imported chat, as the line describes it.
    AcceptImported(ImportedSetupOffer),
    /// Drops a copy whose folder does not exist.
    Drop,
    /// Shows the presets to choose from.
    ChoosePreset,
    /// Goes on with the preset and model of the other chats.
    UseWithoutPreset,
}

/// The line that says what the open chat has from its folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderSetupLine {
    pub text: String,
    /// Buttons, with their labels.
    pub actions: Vec<(FolderSetupAction, &'static str)>,
    /// Nothing can be sent until the user picks one of the actions.
    pub blocks_sending: bool,
    /// The user decides by this text, so all of it must be visible.
    pub shows_full_text: bool,
}

/// Everything the UI tracks about folder setups.
#[derive(Debug, Clone, Default)]
pub struct FolderUiState {
    pub editor: Option<FolderEditor>,
    /// Number of the last request to save a folder.
    pub(crate) last_save_request: u64,
    /// Folder of the chat that is being created, until the engine has loaded it.
    pub(crate) new_chat_folder: Option<FolderId>,
    /// Chat for which the user is choosing another preset.
    pub(crate) choosing_preset: Option<ConversationId>,
}

impl ShaleUiState {
    /// Applies an engine event, then forgets the folder of a chat that is not being created
    /// any more.
    pub fn apply_engine_event(&mut self, event: CoreEvent) -> CoreEventEffect {
        let effect = self.apply_core_event(event);
        if self.pending_create_request_id.is_none() {
            self.folder_ui.new_chat_folder = None;
        }
        effect
    }

    /// Whether the open chat has a preset from its folder, or one picked in its place.
    pub(crate) fn is_folder_preset_chat(&self) -> bool {
        self.active_tree.as_ref().is_some_and(|tree| {
            let folder = tree.conversation().active_folder_context();
            folder.is_some_and(|folder| folder.preset_id.is_some())
        })
    }

    /// The selection for requests outside of chats. That of an open chat counts, unless it
    /// comes from a folder.
    pub(crate) fn selection_outside_chats(&self) -> ChatSelection {
        if self.is_folder_preset_chat() {
            self.default_selection()
        } else {
            self.active_selection()
        }
    }

    /// Applies a preset that the user picked.
    ///
    /// In a chat with a preset from its folder, the pick replaces that preset in this chat
    /// only. Everything the picked preset leaves open, such as the model, comes from the
    /// workspace and not from the folder. In any other chat it becomes the workspace preset.
    pub(crate) fn pick_preset(&mut self, preset: &AssistantPreset) {
        if self.is_folder_preset_chat() {
            let base = ChatSelection {
                model_chosen: false,
                ..self.default_selection()
            };
            self.apply_preset_to_this_chat(base, preset);
        } else {
            self.apply_preset(preset);
        }
    }

    /// Makes a preset that was just saved from the current selection the selected one.
    pub(crate) fn adopt_saved_preset(&mut self, preset: &AssistantPreset) {
        if self.is_folder_preset_chat() {
            self.apply_preset_to_this_chat(self.active_selection(), preset);
        } else {
            self.apply_preset(preset);
        }
    }

    /// The open chat, if `preset_id` was picked for this chat only.
    pub(crate) fn chat_with_own_preset(&self, preset_id: PresetId) -> Option<ConversationId> {
        let chat = self.active_tree.as_ref()?.conversation();
        (chat.preset_over_workspace() == Some(preset_id)).then_some(chat.id)
    }

    /// Lets the open chat go on with the preset and model of the other chats. The line above
    /// the composer has named that model, so this is a choice of the user.
    pub(crate) fn use_chat_without_preset(&mut self) {
        let mut selection = self.default_selection();
        selection.model_chosen = true;
        self.use_selection_in_this_chat(selection);
    }

    /// Removes a deleted preset from the lists and from the workspace selection. Returns
    /// whether the selection of the open chat changed.
    pub(crate) fn forget_preset(&mut self, preset_id: PresetId) -> bool {
        let before = self.active_selection();
        self.presets.retain(|preset| preset.id != preset_id);
        let next = self.presets.first().map(|preset| preset.id);
        let is_chat_open = self.active_tree.is_some();
        self.with_default_selection(|state| {
            if state.active_preset_id == Some(preset_id) && !is_chat_open {
                state.active_preset_id = next;
            }
        });
        if is_chat_open && self.active_preset_id == Some(preset_id) {
            // An open chat keeps its saved prompt but must not be relabelled as another preset.
            self.active_preset_id = self.kept_id_of_missing_preset(preset_id);
        }
        self.refresh_conversation_selection();
        self.active_selection() != before
    }

    /// The ID of a deleted preset stays on the open chat in two cases: "Local Private" can be
    /// the only record that the chat must stay local, and without the preset from its folder
    /// the chat must ask, see [`Self::missing_preset_reason`].
    pub(crate) fn kept_id_of_missing_preset(&self, preset_id: PresetId) -> Option<PresetId> {
        let is_kept =
            preset_id == LOCAL_PRIVATE_PRESET_ID || self.chat_with_own_preset(preset_id).is_some();
        is_kept.then_some(preset_id)
    }

    /// Why the open chat must not send anything: its own preset was removed.
    ///
    /// The preset may have named a local model, so the chat must not move to the workspace
    /// model, which can be hosted, before the user has said so.
    pub(crate) fn missing_preset_reason(&self) -> Option<String> {
        self.missing_preset_reason_of(self.active_tree.as_ref()?.conversation())
    }

    fn missing_preset_reason_of(&self, chat: &Conversation) -> Option<String> {
        let id = chat.preset_over_workspace()?;
        // Until the engine has sent the stored presets, only the built-in ones are known.
        if !self.presets_loaded || self.presets.iter().any(|preset| preset.id == id) {
            return None;
        }
        Some(match chat.active_folder_context() {
            Some(folder) if folder.preset_id == Some(id) => {
                format!(
                    "The preset of folder \"{}\" was removed",
                    folder.folder_name
                )
            }
            _ => "The preset chosen for this chat was removed".to_owned(),
        })
    }

    /// The preset to name when creating a chat: none in a folder with a default preset,
    /// so that the folder's applies.
    pub(crate) fn preset_for_new_chat(&self, folder_id: Option<FolderId>) -> Option<PresetId> {
        let folder = folder_id.and_then(|id| self.folders.iter().find(|folder| folder.id == id));
        match folder.and_then(|folder| folder.default_preset_id) {
            Some(_) => None,
            None => self.active_preset_id,
        }
    }

    /// Lets the first message of a chat that was just created use the preset that the chat has
    /// from its folder. That chat need not be the open one. Returns why nothing may be sent.
    pub(crate) fn apply_folder_preset_to_pending(
        &self,
        chat: &Conversation,
        pending: &mut PendingSend,
    ) -> Result<(), String> {
        let Some(id) = chat.preset_over_workspace() else {
            return Ok(());
        };
        if let Some(reason) = self.missing_preset_reason_of(chat) {
            return Err(format!("{reason}, so nothing was sent."));
        }
        let Some(preset) = self.presets.iter().find(|preset| preset.id == id) else {
            return Ok(());
        };
        let selection = self.with_preset(self.default_selection(), preset);
        pending.params = selection.params;
        // A picture, or a draft written for another model, keeps the model it names.
        if !pending.is_one_off {
            pending.provider_id = selection.provider_id;
            pending.provider = selection.provider;
            pending.model_id = selection.model_id;
            pending.model_chosen = false;
        }
        // The message was checked with another model before.
        pending.provider_id = self
            .card_for_request(
                pending.provider_id,
                pending.provider,
                &pending.model_id,
                pending.params.local_only,
            )
            .map_err(|err| format!("{}: {err}", pending.model_id))?;
        Ok(())
    }

    /// The instructions that apply to the next message, and where the prompt comes from.
    #[must_use]
    pub fn next_turn_instructions(&self) -> ResolvedInstructions<'_> {
        let chat = self.active_tree.as_ref().map(|tree| tree.conversation());
        let folder_preset = chat
            .and_then(|chat| chat.folder_preset_id())
            .and_then(|id| self.presets.iter().find(|preset| preset.id == id));
        // An open chat has its own prompt, also if that is empty.
        let has_prompt = {
            let prompt = self.model_params.system_prompt.as_deref();
            prompt.is_some_and(|prompt| !prompt.trim().is_empty())
        };
        let preset = self
            .active_preset()
            .filter(|_| chat.is_none() || has_prompt);
        // `model_params` holds a copy of the selected preset's prompt. Only a different
        // text was written for this chat.
        let selected_prompt = folder_preset
            .or(preset)
            .and_then(AssistantPreset::effective_prompt);
        let chat_prompt = self
            .model_params
            .system_prompt
            .as_deref()
            .filter(|prompt| Some(prompt.trim()) != selected_prompt.map(str::trim));
        resolve_instructions(InstructionLayers {
            chat_prompt,
            folder: chat.and_then(|chat| chat.folder_context.as_ref()),
            folder_preset,
            preset,
        })
    }

    /// Describes what "Use them" would apply in an imported chat, and identifies exactly
    /// that for the engine.
    ///
    /// The file names its preset only by ID. The preset that has this ID here is one of the
    /// user's own, so it is called that, with the provider and model it would switch to.
    fn imported_setup_offer(&self, context: &FolderContext) -> (String, ImportedSetupOffer) {
        let preset = context
            .preset_id
            .and_then(|id| self.presets.iter().find(|preset| preset.id == id));
        let mut parts = Vec::new();
        if context.instructions.is_some() {
            parts.push("instructions".to_owned());
        }
        if let Some(preset) = preset {
            parts.push(format!(
                "your preset \"{}\" ({})",
                truncate_conversation_title(&preset.name),
                self.model_with_preset(preset)
            ));
        } else if context.preset_id.is_some() {
            parts.push("a preset you do not have".to_owned());
        }
        (parts.join(", "), ImportedSetupOffer::new(context, preset))
    }

    /// Model and provider of a chat that switches from the workspace selection to `preset`.
    fn model_with_preset(&self, preset: &AssistantPreset) -> String {
        let selection = self.with_preset(self.default_selection(), preset);
        let kind_name = selection.provider.display_name();
        let card = self
            .providers
            .iter()
            .find(|card| Some(card.id) == selection.provider_id);
        let provider = match card {
            Some(card) if card.display_name != kind_name => {
                format!("{}, {kind_name}", card.display_name)
            }
            None if selection.provider_id == Some(ProviderId::UNRESOLVED) => {
                format!("{kind_name}, where you still have to choose a provider")
            }
            _ => kind_name.to_owned(),
        };
        format!("{} from {provider}", selection.model_id)
    }

    /// Says what the open chat has from its folder, with the buttons that change it. `None`
    /// when folders play no part in this chat.
    #[must_use]
    pub fn folder_setup_line(&self) -> Option<FolderSetupLine> {
        use FolderSetupAction as Action;

        let chat = self.active_tree.as_ref()?.conversation();
        if let Some(reason) = self.missing_preset_reason() {
            let default = self.default_selection();
            return Some(FolderSetupLine {
                text: format!(
                    "{reason}, so nothing is sent (without a preset, this chat uses {} from {}).",
                    default.model_id,
                    default.provider.display_name()
                ),
                actions: vec![
                    (Action::ChoosePreset, "Choose a preset"),
                    (Action::UseWithoutPreset, "Use without a preset"),
                ],
                blocks_sending: true,
                shows_full_text: true,
            });
        }
        let mut parts = Vec::new();
        if let Some(folder) = &chat.folder_context {
            if folder.instructions.is_some() {
                parts.push("instructions".to_owned());
            }
            if let Some(preset) = chat
                .folder_preset_id()
                .and_then(|id| self.presets.iter().find(|preset| preset.id == id))
            {
                parts.push(format!("preset {}", preset.name));
            }
        }
        let used = if parts.is_empty() {
            "nothing in use".to_owned()
        } else {
            parts.join(", ")
        };
        let folder = self
            .folders
            .iter()
            .find(|folder| Some(folder.id) == chat.folder_id);
        let setup = folder_setup(chat, &self.folders);
        let shows_full_text = matches!(setup, FolderSetup::Imported(_));
        let (text, actions) = match setup {
            FolderSetup::None => return None,
            FolderSetup::Current(name) => (format!("From folder {name}: {used}"), vec![]),
            FolderSetup::Outdated(name) => (
                format!("From folder {name}, before it was edited: {used}"),
                vec![(Action::UseCurrent, "Use current")],
            ),
            FolderSetup::NotUsed(name) => {
                let has_text = folder.is_some_and(|folder| folder.instructions.is_some());
                let what = if has_text { "instructions" } else { "settings" };
                (
                    format!("Folder {name} has {what} this chat does not use"),
                    vec![(Action::UseFolder, "Use them")],
                )
            }
            FolderSetup::Kept(name) => (
                format!("Kept from folder {name}: {used}"),
                vec![(Action::Drop, "Stop using")],
            ),
            FolderSetup::Imported(name) => {
                let (what, offer) = self.imported_setup_offer(chat.folder_context.as_ref()?);
                (
                    // The name comes from the file and must not push the rest out of view.
                    format!(
                        "Imported from folder \"{}\", not in use: {what}",
                        truncate_conversation_title(name)
                    ),
                    vec![
                        (Action::AcceptImported(offer), "Use them"),
                        if folder.is_some() {
                            (Action::UseCurrent, "Use current")
                        } else {
                            (Action::Drop, "Remove")
                        },
                    ],
                )
            }
        };
        Some(FolderSetupLine {
            text,
            actions,
            blocks_sending: false,
            shows_full_text,
        })
    }

    /// Says what a JSON export of the open chat contains from its folder, so that nobody
    /// shares private instructions unknowingly.
    #[must_use]
    pub fn folder_export_notice(&self) -> Option<String> {
        let chat = self.active_tree.as_ref()?.conversation();
        let folder = chat.folder_context.as_ref()?;
        let name = &folder.folder_name;
        let what = if folder.instructions.is_some() {
            format!("the instructions this chat has from folder \"{name}\", and the folder's name")
        } else {
            format!("the name of folder \"{name}\"")
        };
        Some(format!(
            "The JSON file also contains {what}. The Markdown file does not."
        ))
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{Conversation, ConversationTree, Folder, PromptSource, ProviderKind};

    use super::*;

    /// Workspace on the first built-in preset, folder on the second.
    fn state_with_folder() -> (ShaleUiState, Folder, AssistantPreset) {
        let mut state = ShaleUiState::loaded();
        let workspace = state.presets[0].clone();
        state.apply_preset(&workspace);
        let preset = state.presets[1].clone();
        let mut folder = Folder::new("Client X", 0);
        folder.instructions = Some("Folder rules.".into());
        folder.default_preset_id = Some(preset.id);
        state.folders = vec![folder.clone()];
        (state, folder, preset)
    }

    fn open(state: &mut ShaleUiState, chat: &Conversation) -> CoreEventEffect {
        state.apply_engine_event(CoreEvent::ConversationLoaded {
            tree: Box::new(ConversationTree::new(chat.clone())),
        })
    }

    #[test]
    fn folder_preset_applies_to_its_chat_only() {
        let (mut state, folder, preset) = state_with_folder();
        let workspace_id = state.active_preset_id;
        let saved = state.to_preferences();
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder));

        assert!(open(&mut state, &chat).sync_model_params);
        assert_eq!(state.active_preset_id, Some(preset.id));
        let resolved = state.next_turn_instructions();
        assert_eq!(resolved.source, PromptSource::Folder);
        assert_eq!(
            resolved.system_prompt().unwrap(),
            format!("Folder rules.\n\n{}", preset.system_prompt)
        );
        // Preferences and Quick Ask keep the workspace selection.
        assert_eq!(state.to_preferences(), saved);
        assert_eq!(state.default_selection().preset_id, workspace_id);

        // A later change of a parameter survives the echo of saved preferences.
        state.model_params.temperature = Some(0.11);
        state.commit_sampling_choice();
        state.bind_active_conversation();
        assert_eq!(state.to_preferences(), saved);
        state.apply_engine_event(CoreEvent::PreferencesLoaded { preferences: saved });
        assert_eq!(state.active_preset_id, Some(preset.id));
        assert_eq!(state.model_params.temperature, Some(0.11));

        open(&mut state, &Conversation::new("unfiled"));
        assert_eq!(state.active_preset_id, None);
        assert_eq!(state.default_selection().preset_id, workspace_id);
        assert_eq!(state.next_turn_instructions().folder_instructions, None);
    }

    #[test]
    fn picked_preset_replaces_the_one_from_the_folder() {
        let (mut state, folder, _) = state_with_folder();
        let picked = state.presets[2].clone();
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder));
        open(&mut state, &chat);

        state.pick_preset(&picked);
        state.bind_active_conversation();
        assert_eq!(state.chat_with_own_preset(picked.id), Some(chat.id));
        chat.preset_id = Some(picked.id);
        state.apply_engine_event(CoreEvent::ConversationUpdated {
            conversation: chat.clone(),
        });
        assert_eq!(state.active_preset_id, Some(picked.id));
        let resolved = state.next_turn_instructions();
        assert_eq!(resolved.source, PromptSource::Preset);
        assert_eq!(resolved.folder_instructions, Some("Folder rules."));

        // Outside a folder setup, picking a preset records nothing on the chat.
        open(&mut state, &Conversation::new("unfiled"));
        state.pick_preset(&picked);
        state.bind_active_conversation();
        assert_eq!(state.chat_with_own_preset(picked.id), None);
        assert_eq!(state.to_preferences().model_params, state.model_params);
    }

    /// Workspace on a hosted model. The folder's preset names a local one, and a third
    /// preset names none.
    fn state_with_local_folder() -> (ShaleUiState, Conversation, AssistantPreset) {
        let (mut state, folder, preset) = state_with_folder();
        state.select_model(ProviderKind::Anthropic, "hosted-model");
        for p in &mut state.presets {
            let is_local = p.id == preset.id;
            p.default_provider = is_local.then_some(ProviderKind::Ollama);
            p.default_model = is_local.then(|| "local-model".to_owned());
        }
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder));
        let without_model = state.presets[2].clone();
        (state, chat, without_model)
    }

    #[test]
    fn folder_model_never_reaches_the_workspace_or_quick_ask() {
        let (mut state, chat, picked) = state_with_local_folder();
        let saved = state.to_preferences();
        let workspace_preset = state.active_preset_id;
        open(&mut state, &chat);
        assert_eq!(state.active_model_id, "local-model");
        assert_eq!(state.quick_ask.provider, ProviderKind::Anthropic);
        assert_eq!(state.quick_ask.model_id, "hosted-model");

        // The picked preset names no model, so the chat uses the one of the workspace.
        state.pick_preset(&picked);
        state.bind_active_conversation();
        assert_eq!(state.active_preset_id, Some(picked.id));
        assert_eq!(state.active_provider, ProviderKind::Anthropic);
        assert_eq!(state.active_model_id, "hosted-model");
        // The pick is for this chat only.
        assert_eq!(state.to_preferences(), saved);
        open(&mut state, &Conversation::new("unfiled"));
        assert_eq!(state.default_selection().preset_id, workspace_preset);
        assert_eq!(state.active_model_id, "hosted-model");
    }

    #[test]
    fn removed_folder_preset_blocks_sending_until_the_user_chooses() {
        let (mut state, chat, picked) = state_with_local_folder();
        let removed = chat.preset_id.unwrap();
        open(&mut state, &chat);
        assert_eq!(state.missing_preset_reason(), None);

        assert!(state.forget_preset(removed));
        let line = state.folder_setup_line().unwrap();
        assert!(line.blocks_sending);
        assert!(
            line.text
                .contains("The preset of folder \"Client X\" was removed")
        );
        assert!(line.text.contains("hosted-model"), "{}", line.text);
        let labels: Vec<_> = line.actions.iter().map(|(_, label)| *label).collect();
        assert_eq!(labels, ["Choose a preset", "Use without a preset"]);
        // The same after the chat is opened again.
        open(&mut state, &Conversation::new("unfiled"));
        assert_eq!(state.missing_preset_reason(), None);
        open(&mut state, &chat);
        assert!(state.missing_preset_reason().is_some());

        state.use_chat_without_preset();
        state.bind_active_conversation();
        assert_eq!(state.missing_preset_reason(), None);
        assert_eq!(state.active_model_id, "hosted-model");

        open(&mut state, &chat);
        state.pick_preset(&picked);
        state.bind_active_conversation();
        assert_eq!(state.missing_preset_reason(), None);
        // A preset the user picked for this chat can be removed as well.
        state.forget_preset(picked.id);
        let reason = state.missing_preset_reason().unwrap();
        assert_eq!(reason, "The preset chosen for this chat was removed");
    }

    #[test]
    fn imported_folder_setup_waits_for_the_user() {
        let (mut state, mut chat, _) = state_with_local_folder();
        chat.folder_id = None;
        chat.folder_context.as_mut().unwrap().imported = true;
        // As every import does.
        chat.preset_id = None;
        open(&mut state, &chat);
        assert_eq!(state.active_model_id, "hosted-model");
        assert_eq!(state.next_turn_instructions().folder_instructions, None);
        let line = state.folder_setup_line().unwrap();
        // The chat would move from the hosted workspace model to the one of this preset.
        let preset = state.presets[1].clone();
        let offered = format!(
            "not in use: instructions, your preset \"{}\" (local-model from Ollama)",
            preset.name
        );
        assert!(line.text.ends_with(&offered), "{}", line.text);
        assert!(line.shows_full_text);
        let context = chat.folder_context.clone().unwrap();
        let offer = ImportedSetupOffer::new(&context, Some(&preset));
        assert_eq!(line.actions[0].0, FolderSetupAction::AcceptImported(offer));
        assert_eq!(line.actions[1].0, FolderSetupAction::Drop);
        assert!(state.folder_export_notice().unwrap().contains("Client X"));

        // The preset now names a hosted model. The line says so and offers something else.
        state.presets[1].default_provider = Some(ProviderKind::OpenAi);
        state.presets[1].default_model = Some("remote-model".into());
        let changed = state.folder_setup_line().unwrap();
        assert!(changed.text.contains("remote-model from OpenAI"));
        assert_ne!(changed.actions[0], line.actions[0]);

        state.presets.remove(1);
        let missing = state.folder_setup_line().unwrap();
        assert!(missing.text.contains("a preset you do not have"));

        // A long name from the file does not hide what is offered.
        chat.folder_context.as_mut().unwrap().folder_name = "x".repeat(5000);
        open(&mut state, &chat);
        assert!(state.folder_setup_line().unwrap().text.len() < 200);
    }

    fn line(state: &ShaleUiState) -> (String, Option<&'static str>) {
        let line = state.folder_setup_line().unwrap();
        (line.text, line.actions.first().map(|(_, label)| *label))
    }

    #[test]
    fn folder_line_and_context_estimate_follow_the_chat() {
        let (mut state, folder, _) = state_with_folder();
        let mut chat = Conversation::new("chat");
        open(&mut state, &chat);
        assert_eq!(state.folder_setup_line(), None);

        chat.folder_id = Some(folder.id);
        open(&mut state, &chat);
        assert_eq!(line(&state).1, Some("Use them"));

        let mut folder = folder;
        state.folders[0].instructions = None;
        let settings_only = "Folder Client X has settings this chat does not use";
        assert_eq!(line(&state).0, settings_only);
        folder.default_preset_id = None;
        state.folders = vec![folder.clone()];
        let before = state.next_turn_context_budget("").breakdown.system_tokens;
        chat.join_folder(Some(&folder));
        open(&mut state, &chat);
        assert_eq!(
            line(&state),
            ("From folder Client X: instructions".into(), None)
        );
        let after = state.next_turn_context_budget("").breakdown.system_tokens;
        assert!(after > before);

        state.folders[0].instructions = Some("New rules.".into());
        assert_eq!(line(&state).1, Some("Use current"));
        state.folders.clear();
        let (text, action) = line(&state);
        assert_eq!(text, "Kept from folder Client X: instructions");
        assert_eq!(action, Some("Stop using"));
    }

    /// The model of a chat before it was moved into the folder must not decide any more, and a
    /// chat that ran on this computer asks before a preset takes it to a hosted model.
    #[test]
    fn moved_chat_follows_the_folder_and_asks_before_it_leaves_this_computer() {
        for ran_locally in [false, true] {
            let (mut state, folder, preset) = state_with_folder();
            for p in &mut state.presets {
                p.default_provider = (p.id == preset.id).then_some(ProviderKind::Anthropic);
                p.default_model = (p.id == preset.id).then(|| "folder-model".to_owned());
            }
            let mut tree = ConversationTree::new(Conversation::new("chat"));
            let id = tree.conversation().id;
            let (provider, model) = if ran_locally {
                (ProviderKind::Ollama, "local-model")
            } else {
                (ProviderKind::OpenAi, "other-model")
            };
            let question = tree
                .insert_message(shale_core::Message::user(id, None, "Private"))
                .expect("insert question");
            tree.insert_message(shale_core::Message::assistant(
                id,
                Some(question),
                provider,
                model,
                "Answer",
                shale_core::MessageStatus::Complete,
            ))
            .expect("insert answer");
            state.apply_engine_event(CoreEvent::ConversationLoaded {
                tree: Box::new(tree.clone()),
            });
            assert_eq!(state.active_model_id, model);

            let mut moved = tree.conversation().clone();
            moved.join_folder(Some(&folder));
            state.apply_engine_event(CoreEvent::ConversationUpdated {
                conversation: moved,
            });
            assert_eq!(state.active_model_id, "folder-model");
            let asks = matches!(
                state.active_request_provider_id(),
                Err(shale_core::ProviderChoiceError::WouldLeaveDevice(_))
            );
            assert_eq!(asks, ran_locally);
        }
    }

    /// A first message can arrive when another chat is open. The new chat decides, not that one.
    #[test]
    fn first_message_uses_the_preset_of_its_own_folder_chat() {
        let (mut state, chat, _) = state_with_local_folder();
        let request_id = state.begin_create_conversation();
        state.pending_sends.push(PendingSend {
            request_id,
            content: "private question".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: "hosted-model".into(),
            model_chosen: true,
            is_one_off: false,
            params: shale_core::ModelParams::default(),
            use_knowledge: false,
            knowledge_overrides: std::collections::HashMap::new(),
        });
        state.pending_create_request_id = None;
        open(&mut state, &Conversation::new("other"));
        let effect = state.apply_engine_event(CoreEvent::ConversationCreated {
            request_id: Some(request_id),
            tree: Box::new(ConversationTree::new(chat)),
        });
        let sent = effect.flush_pending_send.expect("message is sent").pending;
        assert_eq!(sent.provider, ProviderKind::Ollama);
        assert_eq!(sent.model_id, "local-model");
        assert_eq!(state.active_model_id, "hosted-model");
    }
}
