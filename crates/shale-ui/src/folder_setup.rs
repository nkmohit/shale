//! Folder instructions and default presets in the open chat.
//!
//! `ShaleUiState::active_*` and `model_params` describe what the next message will use.
//! While a chat that has a preset from its folder is open, they hold that preset, and the
//! workspace selection is kept aside. Other chats, Quick Ask and saved preferences
//! therefore never pick up a folder's preset.

use shale_core::{
    AssistantPreset, ConversationId, CoreEvent, FolderId, FolderSetup, InstructionLayers,
    ModelParams, PresetId, ProviderId, ProviderKind, ResolvedInstructions, folder_setup,
    resolve_instructions,
};

use crate::state::{CoreEventEffect, PendingSend, ShaleUiState};

/// Preset, model and parameters that the next message would use.
#[derive(Debug, Clone)]
pub(crate) struct Selection {
    pub(crate) preset_id: Option<PresetId>,
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: String,
    pub(crate) params: ModelParams,
}

/// Folder whose instructions and default preset are being edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderEditor {
    pub folder_id: FolderId,
    pub default_preset_id: Option<PresetId>,
}

/// Everything the UI tracks about folder setups.
#[derive(Debug, Clone, Default)]
pub struct FolderUiState {
    pub editor: Option<FolderEditor>,
    /// Folder of the chat that is being created, until the engine has loaded it.
    pub(crate) new_chat_folder: Option<FolderId>,
    /// Chat and preset that the active selection was last taken from.
    applied: Option<(ConversationId, PresetId)>,
    /// Workspace selection, kept aside while a folder's preset is active.
    workspace: Option<Selection>,
}

impl ShaleUiState {
    fn selection(&self) -> Selection {
        Selection {
            preset_id: self.active_preset_id,
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            params: self.model_params.clone(),
        }
    }

    fn set_selection(&mut self, selection: Selection) {
        self.active_preset_id = selection.preset_id;
        self.active_provider_id = selection.provider_id;
        self.active_provider = selection.provider;
        self.active_model_id = selection.model_id;
        self.model_params = selection.params;
        self.sync_quick_ask_model();
    }

    /// The selection that belongs to the workspace, not to the open folder chat.
    pub(crate) fn workspace_selection(&self) -> Selection {
        let kept_aside = self.folder_ui.workspace.clone();
        kept_aside.unwrap_or_else(|| self.selection())
    }

    /// Applies an engine event, then lets the open chat follow its folder's preset.
    pub fn apply_engine_event(&mut self, event: CoreEvent) -> CoreEventEffect {
        // These events carry the workspace selection, so they must not overwrite the one
        // of the open folder chat.
        let is_workspace_event = matches!(
            event,
            CoreEvent::PresetsUpdated { .. } | CoreEvent::PreferencesLoaded { .. }
        );
        let mut chat_selection = None;
        if is_workspace_event && let Some(workspace) = self.folder_ui.workspace.take() {
            chat_selection = Some(self.selection());
            self.set_selection(workspace);
        }
        let mut effect = self.apply_core_event(event);
        if let Some(chat_selection) = chat_selection {
            self.folder_ui.workspace = Some(self.selection());
            self.set_selection(chat_selection);
        }
        effect.sync_model_params |= self.sync_folder_preset();
        if !self.awaiting_new_conversation {
            self.folder_ui.new_chat_folder = None;
        }
        effect
    }

    /// Loads the preset that the open chat has from its folder (or that the user picked in
    /// its place), and returns to the workspace selection when no such chat is open.
    ///
    /// Does nothing while the same chat stays open with the same preset, so later changes
    /// to the model or to parameters are kept. Returns whether the selection changed.
    pub(crate) fn sync_folder_preset(&mut self) -> bool {
        let chat = self.active_tree.as_ref().map(|tree| tree.conversation());
        let wanted = chat
            .filter(|chat| {
                let folder = chat.folder_context.as_ref();
                folder.is_some_and(|folder| folder.preset_id.is_some())
            })
            .and_then(|chat| Some((chat.id, chat.preset_id?)))
            // A deleted preset is skipped.
            .filter(|(_, id)| self.presets.iter().any(|preset| preset.id == *id));
        if wanted == self.folder_ui.applied {
            return false;
        }
        self.folder_ui.applied = wanted;

        let preset =
            wanted.and_then(|(_, id)| self.presets.iter().find(|preset| preset.id == id).cloned());
        let workspace = self.folder_ui.workspace.take();
        let Some(preset) = preset else {
            let Some(workspace) = workspace else {
                return false;
            };
            self.set_selection(workspace);
            return true;
        };
        let workspace = workspace.unwrap_or_else(|| self.selection());
        self.set_selection(workspace.clone());
        self.folder_ui.workspace = Some(workspace);
        let previous_provider = self.active_provider;
        self.apply_preset(&preset);
        if self.active_provider != previous_provider {
            // Requests go to the provider ID first, and the old one belongs to another provider.
            self.select_model(self.active_provider, self.active_model_id.clone());
        }
        true
    }

    /// Records that the user picked `preset_id` while a chat with a folder preset is open.
    ///
    /// The pick replaces the folder's preset in this chat and, like every pick, becomes the
    /// workspace selection. Returns the chat to save it on.
    pub(crate) fn pick_preset_over_folder(
        &mut self,
        preset_id: PresetId,
    ) -> Option<ConversationId> {
        let chat = self.active_tree.as_mut()?.conversation_mut();
        chat.folder_context.as_ref()?.preset_id?;
        chat.preset_id = Some(preset_id);
        self.folder_ui.applied = Some((chat.id, preset_id));
        self.folder_ui.workspace = None;
        Some(chat.id)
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

    /// Lets a message typed before its folder chat was loaded use the folder's preset.
    pub(crate) fn apply_folder_preset_to_pending(&self, pending: &mut PendingSend) {
        if self.folder_ui.applied.is_some() {
            pending.provider_id = self.active_provider_id;
            pending.provider = self.active_provider;
            pending.model_id.clone_from(&self.active_model_id);
            pending.params = self.model_params.clone();
        }
    }

    /// The instructions that apply to the next message, and where the prompt comes from.
    #[must_use]
    pub fn next_turn_instructions(&self) -> ResolvedInstructions<'_> {
        let chat = self.active_tree.as_ref().map(|tree| tree.conversation());
        let folder_preset = chat
            .and_then(|chat| chat.folder_preset_id())
            .and_then(|id| self.presets.iter().find(|preset| preset.id == id));
        let preset = self.active_preset();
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

    /// One line that says what the open chat has from its folder, and the label of the
    /// button that changes it. `None` when folders play no part in this chat.
    #[must_use]
    pub fn folder_setup_line(&self) -> Option<(String, Option<&'static str>)> {
        let chat = self.active_tree.as_ref()?.conversation();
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
        Some(match folder_setup(chat, &self.folders) {
            FolderSetup::None => return None,
            FolderSetup::Current(name) => (format!("From folder {name}: {used}"), None),
            FolderSetup::Outdated(name) => (
                format!("From folder {name}, before it was edited: {used}"),
                Some("Use current"),
            ),
            FolderSetup::NotUsed(name) => (
                format!("Folder {name} has instructions this chat does not use"),
                Some("Use them"),
            ),
            FolderSetup::Kept(name) => (
                format!("Kept from folder {name}: {used}"),
                Some("Stop using"),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{Conversation, ConversationTree, Folder, PromptSource};

    use super::*;

    /// Workspace on the first built-in preset, folder on the second.
    fn state_with_folder() -> (ShaleUiState, Folder, AssistantPreset) {
        let mut state = ShaleUiState::default();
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
        assert_eq!(state.workspace_selection().preset_id, workspace_id);

        // A later change of a parameter survives the echo of saved preferences.
        state.model_params.temperature = Some(0.11);
        state.apply_engine_event(CoreEvent::PreferencesLoaded { preferences: saved });
        assert_eq!(state.active_preset_id, Some(preset.id));
        assert_eq!(state.model_params.temperature, Some(0.11));

        open(&mut state, &Conversation::new("unfiled"));
        assert_eq!(state.active_preset_id, workspace_id);
        assert_eq!(state.next_turn_instructions().folder_instructions, None);
    }

    #[test]
    fn picked_preset_replaces_the_one_from_the_folder() {
        let (mut state, folder, _) = state_with_folder();
        let picked = state.presets[2].clone();
        let mut chat = Conversation::new("chat");
        chat.join_folder(Some(&folder));
        open(&mut state, &chat);

        state.apply_preset(&picked);
        assert_eq!(state.pick_preset_over_folder(picked.id), Some(chat.id));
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
        assert_eq!(state.pick_preset_over_folder(picked.id), None);
    }

    #[test]
    fn folder_line_and_context_estimate_follow_the_chat() {
        let (mut state, folder, _) = state_with_folder();
        let mut chat = Conversation::new("chat");
        open(&mut state, &chat);
        assert_eq!(state.folder_setup_line(), None);

        chat.folder_id = Some(folder.id);
        open(&mut state, &chat);
        assert_eq!(state.folder_setup_line().unwrap().1, Some("Use them"));

        let mut folder = folder;
        folder.default_preset_id = None;
        state.folders = vec![folder.clone()];
        let before = state.next_turn_context_budget("").breakdown.system_tokens;
        chat.join_folder(Some(&folder));
        open(&mut state, &chat);
        assert_eq!(
            state.folder_setup_line(),
            Some(("From folder Client X: instructions".into(), None))
        );
        let after = state.next_turn_context_budget("").breakdown.system_tokens;
        assert!(after > before);

        state.folders[0].instructions = Some("New rules.".into());
        assert_eq!(state.folder_setup_line().unwrap().1, Some("Use current"));
        state.folders.clear();
        let (text, action) = state.folder_setup_line().unwrap();
        assert_eq!(text, "Kept from folder Client X: instructions");
        assert_eq!(action, Some("Stop using"));
    }
}
