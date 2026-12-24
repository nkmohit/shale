//! Preset, model, and parameter selection scoped to the open conversation.
//!
//! `ShaleUiState::active_*` and `model_params` always describe what the next message
//! will use. Opening a conversation loads its own selection into them and parks the
//! workspace default (what new chats start with) in `workspace_selection`, so
//! browsing old chats never changes the default and vice versa.

use shale_core::{
    AppCommand, AssistantPreset, Conversation, ConversationTree, EndpointClass, ModelBinding,
    ModelParams, PresetId, ProviderId, ProviderKind, Role,
};

use crate::state::ShaleUiState;

/// Complete set of choices that determine how the next turn is generated.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChatSelection {
    pub(crate) preset_id: Option<PresetId>,
    pub(crate) provider_id: Option<ProviderId>,
    /// See [`ModelBinding::scanned_url`]. Belongs to this model only.
    pub(crate) scanned_url: Option<String>,
    pub(crate) provider: ProviderKind,
    pub(crate) model_id: String,
    pub(crate) model_chosen: bool,
    pub(crate) endpoint: Option<EndpointClass>,
    pub(crate) params: ModelParams,
}

impl ChatSelection {
    fn binding(&self) -> ModelBinding {
        ModelBinding {
            provider_id: self.provider_id,
            provider: self.provider,
            model_id: self.model_id.clone(),
            endpoint: self.endpoint,
            scanned_url: self.scanned_url.clone(),
            chosen_by_user: self.model_chosen,
        }
    }

    /// Whether `conversation` continues with these choices. The engine fills in a missing card.
    fn is_saved_on(&self, conversation: &Conversation) -> bool {
        conversation.preset_id == self.preset_id
            && conversation.model_params.as_ref() == Some(&self.params)
            && conversation.model_binding.as_ref().is_some_and(|saved| {
                saved.provider == self.provider
                    && saved.model_id == self.model_id
                    && (self.provider_id.is_none() || saved.provider_id == self.provider_id)
            })
    }

    fn write_to(&self, conversation: &mut Conversation) {
        conversation.preset_id = self.preset_id;
        conversation.model_binding = Some(self.binding());
        conversation.model_params = Some(self.params.clone());
    }
}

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
                endpoint: None,
                scanned_url: None,
                chosen_by_user: false,
            });
        }
        cursor = message.parent_id;
    }
    None
}

impl ShaleUiState {
    fn active_selection(&self) -> ChatSelection {
        ChatSelection {
            preset_id: self.active_preset_id,
            provider_id: self.active_provider_id,
            scanned_url: self.active_scanned_url.clone(),
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            model_chosen: self.active_model_chosen,
            endpoint: self.active_endpoint,
            params: self.model_params.clone(),
        }
    }

    fn set_active_selection(&mut self, selection: ChatSelection) {
        self.active_preset_id = selection.preset_id;
        self.active_provider_id = selection.provider_id;
        self.active_scanned_url = selection.scanned_url;
        self.active_provider = selection.provider;
        self.active_model_id = selection.model_id;
        self.active_model_chosen = selection.model_chosen;
        self.active_endpoint = selection.endpoint;
        self.model_params = selection.params;
        self.system_prompt_edited = false;
        self.sync_quick_ask_model();
    }

    /// Returns the selection new chats start with and preferences persist.
    pub(crate) fn default_selection(&self) -> ChatSelection {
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

    /// Re-resolves the open chat's selection after presets, providers, models, or the
    /// conversation header changed. Startup delivers these in any order, and another window may
    /// have changed the chat. An unsaved system prompt edit stays.
    pub(crate) fn refresh_conversation_selection(&mut self) {
        if !self.selection_follows_conversation {
            return;
        }
        let typed = self
            .system_prompt_edited
            .then(|| self.model_params.system_prompt.clone());
        self.restore_conversation_selection();
        if let Some(prompt) = typed {
            self.model_params.system_prompt = prompt;
            self.system_prompt_edited = true;
        }
    }

    /// Lets a chat that this window just created start with what the window shows, or with the
    /// model of the message it was created for. The next bind saves that, so a later change of
    /// the default does not reach the chat.
    pub(crate) fn adopt_selection_of_new_chat(&mut self, created_here: bool) {
        let picked_before_loading = self
            .workspace_selection
            .as_mut()
            .is_some_and(|workspace| std::mem::take(&mut workspace.model_chosen));
        let is_new = self.active_tree.as_ref().is_some_and(|tree| {
            let conversation = tree.conversation();
            tree.is_empty()
                && conversation.model_binding.is_none()
                && conversation.model_params.is_none()
        });
        if !is_new {
            return;
        }
        if let Some(pending) = &self.pending_send {
            self.active_provider_id = pending.provider_id;
            self.active_scanned_url = None;
            self.active_provider = pending.provider;
            self.active_model_id.clone_from(&pending.model_id);
            self.active_model_chosen = pending.model_chosen;
            self.model_params = pending.params.clone();
        } else if created_here && self.preferences_hydrated {
            self.active_model_chosen = picked_before_loading;
        } else {
            return;
        }
        self.active_endpoint = self
            .active_selection()
            .binding()
            .current_endpoint(&self.providers);
        self.selection_follows_conversation = false;
    }

    /// Returns to the workspace default when no conversation is open.
    pub(crate) fn restore_workspace_selection(&mut self) {
        self.selection_follows_conversation = false;
        self.system_prompt_edited = false;
        self.active_model_chosen = false;
        if let Some(workspace) = self.workspace_selection.take() {
            self.set_active_selection(workspace);
        }
    }

    fn resolve_conversation_selection(
        &self,
        tree: &ConversationTree,
        workspace: &ChatSelection,
    ) -> ChatSelection {
        let conversation = tree.conversation();
        let mut selection = workspace.clone();
        selection.model_chosen = false;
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

        if let Some(mut binding) = conversation
            .model_binding
            .clone()
            .or_else(|| last_answering_model(tree))
        {
            self.resolve_bound_provider(&mut binding);
            selection.endpoint = binding
                .endpoint
                .or_else(|| binding.current_endpoint(&self.providers));
            selection.provider_id = binding.provider_id;
            selection.scanned_url = binding.scanned_url;
            selection.provider = binding.provider;
            selection.model_id = binding.model_id;
            selection.model_chosen = binding.chosen_by_user;
        }
        selection
    }

    /// Links `binding` to its card, or marks it as undecided. Never moves it to another card.
    fn resolve_bound_provider(&self, binding: &mut ModelBinding) {
        // Until the engine has reported the stored cards, nobody can tell.
        if !self.providers_loaded {
            return;
        }
        match binding.provider_id {
            Some(ProviderId::UNRESOLVED) => {
                let card = binding
                    .scanned_url
                    .as_deref()
                    .and_then(|url| self.card_at_scanned_url(binding.provider, url));
                if card.is_some() {
                    binding.provider_id = card;
                    binding.scanned_url = None;
                }
            }
            // A removed card stays named, so that the request is refused and no other card takes
            // over. An ID that now belongs to another kind of provider names neither.
            Some(id) => {
                if self
                    .providers
                    .iter()
                    .any(|card| card.id == id && card.kind != binding.provider)
                {
                    binding.provider_id = Some(ProviderId::UNRESOLVED);
                }
            }
            // Imported and older chats recorded only the model.
            None => {
                let uses_default_address = binding.provider != ProviderKind::OpenAiCompatible
                    && !self.providers.iter().any(|c| c.kind == binding.provider);
                if !uses_default_address {
                    binding.provider_id = Some(
                        self.card_for_unnamed_model(binding.provider, &binding.model_id)
                            .map_or(ProviderId::UNRESOLVED, |card| card.id),
                    );
                }
            }
        }
    }

    /// Records an explicit model choice for this chat and for new chats.
    pub(crate) fn commit_model_choice(&mut self) {
        self.selection_follows_conversation = false;
        self.active_model_chosen = true;
        self.active_endpoint = self
            .active_selection()
            .binding()
            .current_endpoint(&self.providers);
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.provider_id = self.active_provider_id;
            workspace.scanned_url.clone_from(&self.active_scanned_url);
            workspace.provider = self.active_provider;
            workspace.model_id.clone_from(&self.active_model_id);
            workspace.endpoint = self.active_endpoint;
        }
    }

    /// Applies an [`AssistantPreset`]'s model and parameters to active UI state.
    pub fn apply_preset(&mut self, preset: &AssistantPreset) {
        self.active_preset_id = Some(preset.id);
        // A preset without a model keeps this chat's model, which must not become the
        // default for new chats.
        let names_a_model = preset.default_provider.is_some() || preset.default_model.is_some();
        if names_a_model {
            self.active_scanned_url = None;
        }
        if let Some(provider) = preset.default_provider {
            self.active_provider_id = self.provider_id_for_preset(provider);
            self.active_provider = provider;
        }
        if let Some(model) = &preset.default_model {
            self.active_model_id = model.clone();
        }
        self.model_params = preset_params(preset);
        self.system_prompt_edited = false;
        self.selection_follows_conversation = false;
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.preset_id = self.active_preset_id;
            workspace.params = self.model_params.clone();
        }
        if names_a_model {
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
        // The editor also reports text that Shale itself put there.
        if self.model_params.system_prompt == prompt {
            return;
        }
        if self.active_tree.is_some() && self.workspace_selection.is_none() {
            self.workspace_selection = Some(self.active_selection());
        }
        self.system_prompt_edited = true;
        self.model_params.system_prompt = prompt;
    }

    /// Records the active selection on the open conversation, returning the command that
    /// persists it, or `None` when it is already recorded.
    pub(crate) fn bind_active_conversation(&mut self) -> Option<AppCommand> {
        let selection = self.active_selection();
        let conversation = self.active_tree.as_mut()?.conversation_mut();
        self.selection_follows_conversation = true;
        self.system_prompt_edited = false;
        let model = selection.binding();
        if conversation.preset_id == selection.preset_id
            && conversation.model_binding.as_ref() == Some(&model)
            && conversation.model_params.as_ref() == Some(&selection.params)
        {
            return None;
        }
        selection.write_to(conversation);
        let conversation_id = conversation.id;
        self.unconfirmed_selection = Some((conversation_id, selection.clone()));
        Some(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id: selection.preset_id,
            model,
            params: selection.params,
        })
    }

    /// Like [`Self::bind_active_conversation`], but only when the user changed the
    /// selection, so merely viewing a chat never writes to it.
    pub(crate) fn bind_edited_conversation(&mut self) -> Option<AppCommand> {
        let is_unchanged = self.selection_follows_conversation && !self.system_prompt_edited;
        if is_unchanged || self.workspace_selection.is_none() {
            return None;
        }
        self.bind_active_conversation()
    }

    /// Keeps a choice made in this window while older versions of the chat still arrive.
    ///
    /// The engine handles the changes of a chat in order and reports each one to all windows.
    /// Whatever arrives before this window's own change was made before it, so it must not put
    /// an earlier model back. Everything after it counts, and all windows end up the same.
    pub(crate) fn keep_unconfirmed_selection(&mut self, conversation: &mut Conversation) {
        if let Some((id, selection)) = &self.unconfirmed_selection
            && *id == conversation.id
        {
            if selection.is_saved_on(conversation) {
                self.unconfirmed_selection = None;
            } else {
                selection.write_to(conversation);
            }
        }
    }
}

#[cfg(test)]
// Private fields of `ShaleUiState` rule out struct update syntax here.
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use shale_core::{CoreEvent, Message, MessageStatus, ProviderConfig};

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
            endpoint: None,
            scanned_url: None,
            chosen_by_user: false,
        }
    }

    fn load_providers(state: &mut ShaleUiState, providers: &[&ProviderConfig]) {
        state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: providers.iter().map(|card| (*card).clone()).collect(),
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
        });
    }

    fn is_refused(state: &ShaleUiState) -> bool {
        state.active_request_provider_id().is_err()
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
    fn a_chat_keeps_its_card_after_it_was_removed() {
        for kind in [ProviderKind::OpenAiCompatible, ProviderKind::Anthropic] {
            let mut local = endpoint("Mine", "http://127.0.0.1:8000/v1");
            local.kind = kind;
            let mut cloud = endpoint("Hosted", "https://api.example.com/v1");
            cloud.kind = kind;
            let mut state = ShaleUiState::default();
            load_providers(&mut state, &[&local, &cloud]);
            let bound = bound_chat(
                &preset("Any"),
                ModelBinding {
                    provider_id: Some(local.id),
                    endpoint: Some(EndpointClass::Local),
                    ..model(kind, "shared-model")
                },
            );
            open(&mut state, &bound);
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));

            load_providers(&mut state, &[&cloud]);
            assert_eq!(state.active_provider_id, Some(local.id));
            assert_eq!(state.active_endpoint, Some(EndpointClass::Local));
            assert!(is_refused(&state), "{kind:?}");

            // Picking a model by hand clears the block and is recorded as the user's choice.
            state.select_model_with_provider(Some(cloud.id), kind, "shared-model");
            assert!(!is_refused(&state));
            let Some(AppCommand::SetConversationSelection { model, .. }) =
                state.bind_active_conversation()
            else {
                panic!("a pick is saved on the chat");
            };
            assert_eq!(model.endpoint, Some(EndpointClass::Hosted));
            assert!(model.chosen_by_user);
        }
    }

    #[test]
    fn a_chat_without_a_recorded_card_is_linked_only_if_one_local_card_can_be_meant() {
        let local = endpoint("vLLM", "http://127.0.0.1:8000/v1");
        let cloud = endpoint("Hosted", "https://api.example.com/v1");
        let old = unbound_chat(ProviderKind::OpenAiCompatible, "old-model");

        let mut state = ShaleUiState::default();
        load_providers(&mut state, &[&local]);
        open(&mut state, &old);
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
        assert!(state.bind_edited_conversation().is_none());

        // The default for new chats uses the hosted card with the same model name. That says
        // nothing about this chat.
        for cards in [vec![&cloud], vec![&local, &cloud], vec![&cloud, &local]] {
            let mut state = ShaleUiState::default();
            load_providers(&mut state, &cards);
            state.select_model_with_provider(
                Some(cloud.id),
                ProviderKind::OpenAiCompatible,
                "old-model",
            );
            open(&mut state, &old);
            assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
            assert!(is_refused(&state));
        }

        // An ID that now belongs to another kind of provider.
        let mut reused = local.clone();
        reused.kind = ProviderKind::Anthropic;
        let mut state = ShaleUiState::default();
        load_providers(&mut state, &[&reused, &cloud]);
        let bound = ModelBinding {
            provider_id: Some(reused.id),
            ..model(ProviderKind::OpenAiCompatible, "m")
        };
        open(&mut state, &bound_chat(&preset("Any"), bound));
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
    }

    #[test]
    fn a_scanned_address_belongs_to_one_chat() {
        let undecided = |url: &str| {
            bound_chat(
                &preset("Any"),
                ModelBinding {
                    provider_id: Some(ProviderId::UNRESOLVED),
                    scanned_url: Some(url.into()),
                    ..model(ProviderKind::OpenAiCompatible, "scanned")
                },
            )
        };
        let first = undecided("http://127.0.0.1:8000/v1");
        let second = undecided("http://127.0.0.1:9000/v1");
        let mut state = ShaleUiState::default();
        load_providers(&mut state, &[]);
        open(&mut state, &first);
        open(&mut state, &second);
        assert!(is_refused(&state));

        let card = endpoint("First", "http://localhost:8000/v1");
        load_providers(&mut state, &[&card]);
        assert!(is_refused(&state), "the card has another address");
        open(&mut state, &first);
        assert_eq!(state.active_request_provider_id(), Ok(Some(card.id)));
        assert_eq!(state.to_preferences().active_scanned_url, None);
    }

    #[test]
    fn a_new_chat_keeps_what_it_started_with_when_the_defaults_change() {
        let shared = preset("Shared");
        let mut state = ShaleUiState::default();
        state.presets = vec![shared.clone()];
        state.preferences_hydrated = true;
        load_providers(&mut state, &[]);
        state.select_model(ProviderKind::Ollama, "local-default");
        state.apply_preset(&shared);
        state.restore_workspace_selection();
        state.awaiting_new_conversation = true;
        let mut tree = ConversationTree::new(Conversation::new("New"));
        tree.conversation_mut().preset_id = Some(shared.id);
        open(&mut state, &tree);
        let Some(AppCommand::SetConversationSelection { model, params, .. }) =
            state.bind_edited_conversation()
        else {
            panic!("a new chat records what it starts with");
        };
        assert_eq!(model.model_id, "local-default");
        assert_eq!(model.endpoint, Some(EndpointClass::Local));
        assert!(!model.chosen_by_user, "the chat only took the default");
        assert_eq!(params.system_prompt.as_deref(), Some("You are Shared."));

        // Another window picks a hosted default and edits the preset.
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: shale_core::AppPreferences {
                active_provider: ProviderKind::OpenAi,
                active_model_id: "cloud-default".into(),
                ..shale_core::AppPreferences::default()
            },
        });
        let mut edited = shared.clone();
        edited.system_prompt = "Edited later.".into();
        state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![edited],
            active_preset_id: Some(shared.id),
        });
        assert_eq!(state.active_model_id, "local-default");
        assert_eq!(state.active_provider, ProviderKind::Ollama);
        assert_eq!(prompt(&state), Some("You are Shared."));
        assert_eq!(state.to_preferences().active_model_id, "cloud-default");
    }

    #[test]
    fn two_windows_with_the_same_chat_end_up_the_same() {
        let shared = preset("Shared");
        let tree = bound_chat(&shared, model(ProviderKind::Ollama, "start"));
        let mut windows = [ShaleUiState::default(), ShaleUiState::default()];
        for window in &mut windows {
            load_providers(window, &[]);
            open(window, &tree);
        }
        let pick = |window: &mut ShaleUiState, model_id: &str| {
            window.select_model(ProviderKind::Ollama, model_id);
            window.bind_active_conversation().expect("a new choice")
        };
        // Both choose before either hears of the other. The engine handles them in this order.
        let commands = [
            pick(&mut windows[1], "second"),
            pick(&mut windows[0], "first"),
        ];
        let mut stored = tree.conversation().clone();
        for command in commands {
            let AppCommand::SetConversationSelection {
                preset_id,
                model,
                params,
                ..
            } = command
            else {
                panic!("unexpected command");
            };
            stored.preset_id = preset_id;
            stored.model_binding = Some(model);
            stored.model_params = Some(params);
            for window in &mut windows {
                window.apply_core_event(CoreEvent::ConversationUpdated {
                    conversation: stored.clone(),
                });
            }
            assert_eq!(windows[0].active_model_id, "first", "own choice stays");
        }
        assert_eq!(windows[1].active_model_id, "first");

        // A prompt that is being typed survives a model change in the other window.
        windows[1].set_system_prompt(Some("Typing".into()));
        let _ = pick(&mut windows[0], "third");
        let header = windows[0].active_tree.as_ref().unwrap().conversation();
        windows[1].apply_core_event(CoreEvent::ConversationUpdated {
            conversation: header.clone(),
        });
        assert_eq!(windows[1].active_model_id, "third");
        assert_eq!(prompt(&windows[1]), Some("Typing"));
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
