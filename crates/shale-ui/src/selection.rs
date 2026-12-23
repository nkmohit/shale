//! Preset, model, and parameter selection scoped to the open conversation.
//!
//! `ShaleUiState::active_*` and `model_params` always describe what the next message
//! will use. Opening a conversation loads its own selection into them and parks the
//! workspace default (what new chats start with) in `workspace_selection`, so
//! browsing old chats never changes the default and vice versa.

use shale_core::{
    AppCommand, AssistantPreset, Conversation, ConversationTree, ModelBinding, ModelParams,
    PresetId, ProviderId, ProviderKind, Role,
};

use crate::state::ShaleUiState;

/// Complete set of choices that determine how the next turn is generated.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ModelSelection {
    pub(crate) preset_id: Option<PresetId>,
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: String,
    pub(crate) params: ModelParams,
}

/// Marks a custom endpoint that could not be identified.
///
/// Never matches a configured provider, so a send fails visibly. `None` would instead
/// let the engine pick any `OpenAiCompatible` endpoint, possibly swapping a local
/// server for a hosted one.
const UNIDENTIFIED_PROVIDER: ProviderId = ProviderId::from_uuid(uuid::Uuid::nil());

/// Resolves a preset's parameters, filling in its system prompt when they carry none.
fn preset_params(preset: &AssistantPreset) -> ModelParams {
    let mut params = preset.default_params.clone();
    if params.system_prompt.is_none() && !preset.system_prompt.is_empty() {
        params.system_prompt = Some(preset.system_prompt.clone());
    }
    params
}

/// Returns the model that wrote the latest assistant message on the active branch.
fn last_answering_model(tree: &ConversationTree) -> Option<ModelBinding> {
    let mut cursor = tree.conversation().active_leaf;
    while let Some(message) = cursor.and_then(|id| tree.get(id)) {
        if message.role == Role::Assistant
            && let (Some(provider), Some(model_id)) = (message.provider_id, &message.model_id)
            && !model_id.trim().is_empty()
        {
            return Some(ModelBinding {
                provider_id: None,
                provider,
                model_id: model_id.clone(),
            });
        }
        cursor = message.parent_id;
    }
    None
}

impl ShaleUiState {
    fn active_selection(&self) -> ModelSelection {
        ModelSelection {
            preset_id: self.active_preset_id,
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            params: self.model_params.clone(),
        }
    }

    fn set_active_selection(&mut self, selection: ModelSelection) {
        self.active_preset_id = selection.preset_id;
        self.active_provider_id = selection.provider_id;
        self.active_provider = selection.provider;
        self.active_model_id = selection.model_id;
        self.model_params = selection.params;
        self.sync_quick_ask_model();
    }

    /// Returns the selection new chats start with and preferences persist.
    pub(crate) fn default_selection(&self) -> ModelSelection {
        self.workspace_selection
            .clone()
            .unwrap_or_else(|| self.active_selection())
    }

    /// Loads the open conversation's own preset, model, and parameters.
    pub(crate) fn restore_conversation_selection(&mut self) {
        let Some(tree) = &self.active_tree else {
            return;
        };
        let workspace = self.default_selection();
        let restored = self.resolve_conversation_selection(tree, &workspace);
        self.workspace_selection = Some(workspace);
        self.selection_follows_conversation = true;
        self.set_active_selection(restored);
    }

    /// Re-resolves a restored selection after presets, providers, models, or the
    /// conversation header changed. Startup delivers these in any order. Does nothing
    /// once the user has changed the selection themselves.
    pub(crate) fn refresh_conversation_selection(&mut self) {
        if self.selection_follows_conversation {
            self.restore_conversation_selection();
        }
    }

    /// Returns to the workspace default when no conversation is open.
    pub(crate) fn restore_workspace_selection(&mut self) {
        self.selection_follows_conversation = false;
        if let Some(workspace) = self.workspace_selection.take() {
            self.set_active_selection(workspace);
        }
    }

    fn resolve_conversation_selection(
        &self,
        tree: &ConversationTree,
        workspace: &ModelSelection,
    ) -> ModelSelection {
        let conversation = tree.conversation();
        let mut selection = workspace.clone();
        let preset = conversation
            .preset_id
            .and_then(|id| self.presets.iter().find(|p| p.id == id));

        if let Some(params) = &conversation.model_params {
            // The snapshot stays valid even when its preset has since been deleted.
            selection.preset_id = preset.map(|p| p.id);
            selection.params = params.clone();
        } else if conversation.preset_id.is_some() && conversation.preset_id != workspace.preset_id
        {
            selection.preset_id = preset.map(|p| p.id);
            match preset {
                Some(preset) => selection.params = preset_params(preset),
                // The persona is gone: continue without one rather than borrowing the
                // workspace's unrelated system prompt.
                None => selection.params.system_prompt = None,
            }
        }

        if let Some(binding) = conversation
            .model_binding
            .clone()
            .or_else(|| last_answering_model(tree))
        {
            selection.provider_id = self.resolve_bound_provider(&binding, workspace);
            selection.provider = binding.provider;
            selection.model_id = binding.model_id;
        }
        selection
    }

    /// Finds the provider instance for `binding` without ever crossing from one kind
    /// or custom endpoint to another.
    fn resolve_bound_provider(
        &self,
        binding: &ModelBinding,
        workspace: &ModelSelection,
    ) -> Option<ProviderId> {
        let bound_id = binding
            .provider_id
            .filter(|id| *id != UNIDENTIFIED_PROVIDER);
        let of_kind = |id: ProviderId| {
            self.providers
                .iter()
                .any(|p| p.id == id && p.kind == binding.provider)
        };
        if let Some(id) = bound_id.filter(|id| of_kind(*id)) {
            return Some(id);
        }
        if binding.provider != ProviderKind::OpenAiCompatible {
            // A re-added provider of the same kind reaches the same service.
            return self
                .providers
                .iter()
                .find(|p| p.kind == binding.provider)
                .map(|p| p.id);
        }
        if let Some(id) = bound_id {
            // Removed custom endpoint: keep pointing at it, because another one may
            // belong to someone else entirely. An id now used by a different kind of
            // provider must not be routed to either.
            let reused = self.providers.iter().any(|p| p.id == id);
            return Some(if reused { UNIDENTIFIED_PROVIDER } else { id });
        }

        // Only the model name is known. Accept the endpoint the user already pairs with
        // it, or the single endpoint that lists it.
        if workspace.provider == binding.provider && workspace.model_id == binding.model_id {
            return workspace.provider_id;
        }
        let mut serving = self.providers.iter().filter(|p| {
            p.kind == binding.provider
                && self
                    .models_by_provider_id
                    .get(&p.id)
                    .is_some_and(|models| models.iter().any(|m| m.id == binding.model_id))
        });
        match (serving.next(), serving.next()) {
            (Some(only), None) => Some(only.id),
            _ => Some(UNIDENTIFIED_PROVIDER),
        }
    }

    /// Returns `true` when the active selection names a custom endpoint that is no
    /// longer configured, so a send could not be routed.
    #[must_use]
    pub fn active_provider_is_missing(&self) -> bool {
        self.active_provider == ProviderKind::OpenAiCompatible
            && self.active_provider_id.is_some_and(|id| {
                !self
                    .providers
                    .iter()
                    .any(|p| p.id == id && p.kind == ProviderKind::OpenAiCompatible)
            })
    }

    /// Records an explicit model choice for this chat and for new chats.
    pub(crate) fn commit_model_choice(&mut self) {
        self.selection_follows_conversation = false;
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.provider_id = self.active_provider_id;
            workspace.provider = self.active_provider;
            workspace.model_id.clone_from(&self.active_model_id);
        }
    }

    /// Applies an [`AssistantPreset`]'s model and parameters to active UI state.
    pub fn apply_preset(&mut self, preset: &AssistantPreset) {
        self.active_preset_id = Some(preset.id);
        if let Some(provider) = preset.default_provider {
            if provider != self.active_provider {
                // The engine routes by instance first, so a stale id would send the
                // preset's model to the previous provider.
                self.active_provider_id = self
                    .providers
                    .iter()
                    .find(|p| p.kind == provider)
                    .map(|p| p.id);
            }
            self.active_provider = provider;
        }
        if let Some(model) = &preset.default_model {
            self.active_model_id = model.clone();
        }
        self.model_params = preset_params(preset);
        self.selection_follows_conversation = false;
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.preset_id = self.active_preset_id;
            workspace.params = self.model_params.clone();
        }
        // A preset without a model keeps this chat's model, which must not become the
        // default for new chats.
        if preset.default_provider.is_some() || preset.default_model.is_some() {
            self.commit_model_choice();
        }
        self.sync_quick_ask_model();
    }

    /// Records an explicit sampling change (temperature, top-p, max tokens, reasoning
    /// effort) for this chat and for new chats.
    pub(crate) fn commit_sampling_choice(&mut self) {
        self.selection_follows_conversation = false;
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.params = ModelParams {
                system_prompt: workspace.params.system_prompt.take(),
                ..self.model_params.clone()
            };
        }
    }

    /// Edits the system prompt of the open chat only, or of the workspace default when
    /// no chat is open.
    pub(crate) fn set_system_prompt(&mut self, prompt: Option<String>) {
        if self.active_tree.is_some() && self.workspace_selection.is_none() {
            self.workspace_selection = Some(self.active_selection());
        }
        self.selection_follows_conversation = false;
        self.model_params.system_prompt = prompt;
    }

    /// Records the active selection on the open conversation, returning the command that
    /// persists it, or `None` when it is already recorded.
    pub(crate) fn bind_active_conversation(&mut self) -> Option<AppCommand> {
        let selection = self.active_selection();
        let conversation: &mut Conversation = self.active_tree.as_mut()?.conversation_mut();
        let model = ModelBinding {
            provider_id: selection.provider_id,
            provider: selection.provider,
            model_id: selection.model_id,
        };
        if conversation.preset_id == selection.preset_id
            && conversation.model_binding.as_ref() == Some(&model)
            && conversation.model_params.as_ref() == Some(&selection.params)
        {
            return None;
        }
        conversation.preset_id = selection.preset_id;
        conversation.model_binding = Some(model.clone());
        conversation.model_params = Some(selection.params.clone());
        Some(AppCommand::SetConversationSelection {
            conversation_id: conversation.id,
            preset_id: selection.preset_id,
            model,
            params: selection.params,
        })
    }

    /// Like [`Self::bind_active_conversation`], but only when the user changed the
    /// selection, so merely viewing a chat never writes to it.
    pub(crate) fn bind_edited_conversation(&mut self) -> Option<AppCommand> {
        if self.selection_follows_conversation || self.workspace_selection.is_none() {
            return None;
        }
        self.bind_active_conversation()
    }
}

#[cfg(test)]
// Private fields of `ShaleUiState` rule out struct update syntax here.
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use shale_core::{CoreEvent, Message, MessageStatus, ModelInfo, ProviderConfig};

    fn preset(name: &str) -> AssistantPreset {
        AssistantPreset {
            id: PresetId::new(),
            name: name.into(),
            description: String::new(),
            icon: "bot".into(),
            system_prompt: format!("You are {name}."),
            default_provider: None,
            default_model: None,
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            hotkey_slot: None,
        }
    }

    fn endpoint(name: &str, base_url: &str) -> ProviderConfig {
        let mut config = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
        config.display_name = name.into();
        config.base_url = base_url.into();
        config
    }

    /// Conversation answered by `model_id`, recorded only on the message (as in chats
    /// that are imported or predate bindings).
    fn unbound_chat(provider: ProviderKind, model_id: &str) -> ConversationTree {
        let mut tree = ConversationTree::new(Conversation::new("Chat"));
        let id = tree.conversation().id;
        let user = tree
            .insert_message(Message::user(id, None, "Hi"))
            .expect("insert user");
        tree.insert_message(Message::assistant(
            id,
            Some(user),
            provider,
            model_id,
            "Hello",
            MessageStatus::Complete,
        ))
        .expect("insert assistant");
        tree
    }

    fn bound_chat(preset: &AssistantPreset, model: ModelBinding) -> ConversationTree {
        let mut tree = ConversationTree::new(Conversation::new("Chat"));
        let conversation = tree.conversation_mut();
        conversation.preset_id = Some(preset.id);
        conversation.model_binding = Some(model);
        conversation.model_params = Some(preset_params(preset));
        tree
    }

    fn model(provider: ProviderKind, model_id: &str) -> ModelBinding {
        ModelBinding {
            provider_id: None,
            provider,
            model_id: model_id.into(),
        }
    }

    fn open(state: &mut ShaleUiState, tree: &ConversationTree) {
        let effect = state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });
        assert!(effect.sync_model_params);
    }

    fn prompt(state: &ShaleUiState) -> Option<&str> {
        state.model_params.system_prompt.as_deref()
    }

    #[test]
    fn switching_conversations_swaps_preset_prompt_and_model() {
        let (reviewer, writer) = (preset("Reviewer"), preset("Writer"));
        let mut state = ShaleUiState::default();
        state.presets = vec![reviewer.clone(), writer.clone()];
        state.apply_preset(&writer);
        state.select_model(ProviderKind::Ollama, "local-default");
        let defaults = state.to_preferences();

        let a = bound_chat(&reviewer, model(ProviderKind::Anthropic, "model-a"));
        let b = bound_chat(&writer, model(ProviderKind::OpenAi, "model-b"));
        for (tree, preset, provider, model_id) in [
            (&a, &reviewer, ProviderKind::Anthropic, "model-a"),
            (&b, &writer, ProviderKind::OpenAi, "model-b"),
            (&a, &reviewer, ProviderKind::Anthropic, "model-a"),
        ] {
            open(&mut state, tree);
            assert_eq!(state.active_preset_id, Some(preset.id));
            assert_eq!(prompt(&state), Some(preset.system_prompt.as_str()));
            assert_eq!(state.active_provider, provider);
            assert_eq!(state.active_model_id, model_id);
            assert!(state.bind_edited_conversation().is_none());
        }

        // Browsing cloud chats must not turn the local default for new chats into a
        // cloud one.
        assert_eq!(state.to_preferences(), defaults);
        state.apply_core_event(CoreEvent::ConversationDeleted {
            conversation_id: a.conversation().id,
        });
        assert_eq!(state.active_provider, ProviderKind::Ollama);
        assert_eq!(state.active_model_id, "local-default");
        assert_eq!(state.active_preset_id, Some(writer.id));
    }

    #[test]
    fn bootstrap_events_after_the_conversation_do_not_override_it() {
        let (reviewer, writer) = (preset("Reviewer"), preset("Writer"));
        let mut tree = unbound_chat(ProviderKind::Ollama, "local-model");
        tree.conversation_mut().preset_id = Some(reviewer.id);
        let mut state = ShaleUiState::default();
        open(&mut state, &tree);

        let preferences = shale_core::AppPreferences {
            active_provider: ProviderKind::OpenAi,
            active_model_id: "cloud-default".into(),
            model_params: preset_params(&writer),
            ..shale_core::AppPreferences::default()
        };
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: preferences.clone(),
        });
        state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![reviewer.clone(), writer.clone()],
            active_preset_id: Some(writer.id),
        });

        assert_eq!(state.active_preset_id, Some(reviewer.id));
        assert_eq!(prompt(&state), Some("You are Reviewer."));
        assert_eq!(state.active_provider, ProviderKind::Ollama);
        assert_eq!(state.active_model_id, "local-model");
        assert_eq!(
            state.to_preferences().active_model_id,
            preferences.active_model_id
        );

        state.restore_workspace_selection();
        assert_eq!(state.active_preset_id, Some(writer.id));
        assert_eq!(state.active_model_id, "cloud-default");
    }

    #[test]
    fn deleted_preset_keeps_the_saved_prompt_and_never_borrows_another() {
        let (gone, writer) = (preset("Gone"), preset("Writer"));
        let mut state = ShaleUiState::default();
        state.presets = vec![writer.clone()];
        state.apply_preset(&writer);

        open(
            &mut state,
            &bound_chat(&gone, model(ProviderKind::Ollama, "local-model")),
        );
        assert_eq!(state.active_preset_id, None);
        assert_eq!(prompt(&state), Some("You are Gone."));
        assert_eq!(state.active_provider, ProviderKind::Ollama);

        let mut unbound = unbound_chat(ProviderKind::Ollama, "local-model");
        unbound.conversation_mut().preset_id = Some(gone.id);
        open(&mut state, &unbound);
        assert_eq!(state.active_preset_id, None);
        assert_eq!(prompt(&state), None);
    }

    #[test]
    fn removed_local_endpoint_is_never_replaced_by_a_cloud_one() {
        let local = endpoint("vLLM", "http://127.0.0.1:8000/v1");
        let cloud = endpoint("Hosted", "https://api.example.com/v1");
        let mut state = ShaleUiState::default();
        state.providers = vec![local.clone(), cloud.clone()];
        state.select_model_with_provider(
            Some(cloud.id),
            ProviderKind::OpenAiCompatible,
            "hosted-model",
        );
        let bound = bound_chat(
            &preset("Any"),
            ModelBinding {
                provider_id: Some(local.id),
                ..model(ProviderKind::OpenAiCompatible, "shared-model")
            },
        );
        open(&mut state, &bound);
        assert_eq!(state.active_provider_id, Some(local.id));
        assert!(!state.active_provider_is_missing());

        state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: vec![cloud.clone()],
            configured_keys: Vec::new(),
            configured_provider_ids: vec![cloud.id],
        });
        assert_eq!(state.active_model_id, "shared-model");
        assert_ne!(state.active_provider_id, Some(cloud.id));
        assert!(
            state.active_provider_id.is_some(),
            "None would let the engine pick the hosted endpoint"
        );
        assert!(state.active_provider_is_missing());

        // A chat that only recorded a model name is not guessed either, until exactly
        // one endpoint is known to serve that model.
        let legacy = unbound_chat(ProviderKind::OpenAiCompatible, "legacy-model");
        open(&mut state, &legacy);
        assert!(state.active_provider_is_missing());
        state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(cloud.id),
            provider: ProviderKind::OpenAiCompatible,
            models: vec![ModelInfo {
                id: "legacy-model".into(),
                provider_kind: ProviderKind::OpenAiCompatible,
                ..shale_core::builtin_model_catalog().remove(0)
            }],
        });
        assert_eq!(state.active_provider_id, Some(cloud.id));

        // Picking a model explicitly clears the block.
        open(&mut state, &bound);
        assert!(state.active_provider_is_missing());
        state.select_model(ProviderKind::Ollama, "other");
        assert!(!state.active_provider_is_missing());
    }

    #[test]
    fn system_prompt_edits_stay_in_their_conversation() {
        let shared = preset("Shared");
        let mut state = ShaleUiState::default();
        state.presets = vec![shared.clone()];
        state.apply_preset(&shared);
        let a = bound_chat(&shared, model(ProviderKind::Ollama, "m"));
        let b = bound_chat(&shared, model(ProviderKind::Ollama, "m"));

        open(&mut state, &a);
        state.set_system_prompt(Some("Only in A".into()));
        let Some(AppCommand::SetConversationSelection {
            conversation_id,
            params,
            ..
        }) = state.bind_edited_conversation()
        else {
            panic!("an edited prompt must be persisted on its conversation");
        };
        assert_eq!(conversation_id, a.conversation().id);
        assert_eq!(params.system_prompt.as_deref(), Some("Only in A"));
        assert!(state.bind_edited_conversation().is_none(), "already saved");

        // Sampling changes still become the default, without leaking the edited prompt.
        state.model_params.temperature = Some(0.1);
        state.commit_sampling_choice();
        let saved = state.to_preferences().model_params;
        assert_eq!(saved.temperature, Some(0.1));
        assert_eq!(saved.system_prompt.as_deref(), Some("You are Shared."));

        open(&mut state, &b);
        assert_eq!(prompt(&state), Some("You are Shared."));
    }

    #[test]
    fn preset_with_another_provider_does_not_keep_the_old_provider_instance() {
        let mut state = ShaleUiState::default();
        state.select_model(ProviderKind::Anthropic, "cloud-model");
        let mut local = preset("Local");
        local.default_provider = Some(ProviderKind::Ollama);
        local.default_model = Some("local-model".into());
        state.apply_preset(&local);

        let expected = state
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::Ollama)
            .map(|p| p.id);
        assert!(expected.is_some());
        assert_eq!(state.active_provider_id, expected);
    }
}
