//! What happens to a chat whose provider is gone or has no key.
//!
//! A chosen provider is never replaced with another one, with or without a key: the composer
//! says what is missing and offers the next step. Only the untouched default of a new
//! installation gives way to a provider that can answer. That stand-in then is the default for
//! new chats, each chat records it like any other model, and the user can go back with one
//! click. A stand-in on this computer or the local network never gives way to a hosted provider
//! by itself, also not after a restart or once a key was added.

use shale_core::{
    AppPreferences, ArenaTarget, DEFAULT_MODEL_ID, EndpointClass, ProviderChoiceError,
    ProviderConfig, ProviderId, ProviderKind,
};

use crate::provider_choice::is_same_endpoint;
use crate::provider_routing::CardSource;
use crate::selection::ChatSelection;
use crate::state::ShaleUiState;

/// A model together with the provider card that serves it.
pub(crate) type CardModel = (Option<ProviderId>, ProviderKind, String);

/// Whether the default for new chats is a model that Shale chose in place of the untouched one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StandIn {
    No,
    /// Chosen in this window. Saved with the first message, because until then no chat uses it.
    Unsaved,
    Saved,
}

impl StandIn {
    pub(crate) fn saved(is_stand_in: bool) -> Self {
        if is_stand_in { Self::Saved } else { Self::No }
    }
}

/// Text every provider client puts in its error when a request needs a key that is not stored.
const MISSING_KEY_ERROR: &str = "API key is not configured";

/// Returns `true` when `error` reports a missing API key rather than a rejected one.
#[must_use]
pub(crate) fn is_missing_key_error(error: &str) -> bool {
    error.contains(MISSING_KEY_ERROR)
}

/// Returns `true` for a model that Ollama lists but forwards to its hosted service.
fn is_ollama_cloud_model(kind: ProviderKind, model_id: &str) -> bool {
    kind == ProviderKind::Ollama && shale_core::is_ollama_cloud_model(model_id)
}

impl ChatSelection {
    /// Whether this is the model a new installation starts with, not picked by the user.
    fn is_factory_model(&self) -> bool {
        self.provider == ProviderKind::Anthropic
            && self.model_id == DEFAULT_MODEL_ID
            && !self.model_chosen
    }
}

impl ShaleUiState {
    /// Lets the untouched default give way to a provider that can answer, and re-resolves the
    /// Quick Ask model. Call this whenever keys, models or local servers changed.
    pub fn sync_active_model(&mut self) {
        // Before both have arrived, a chosen default looks untouched and every key is missing.
        if self.providers_loaded && self.preferences_hydrated {
            self.without_choice(Self::replace_unusable_default);
            self.move_empty_chat_to_stand_in();
        }
        self.sync_quick_ask_model();
    }

    /// Whether the user never chose the default for new chats.
    fn default_may_give_way(&self) -> bool {
        let default = self.default_selection();
        // Picking the same model by hand records its card.
        self.default_stand_in != StandIn::No
            || (default.is_factory_model() && default.provider_id.is_none())
    }

    /// Whether the card is known and there, but cannot answer. A removed card or an unclear one
    /// is not replaced: Shale asks. "Local Private" is not either, whatever its model. A key that
    /// could not be read is not a missing key, so its provider is not replaced either.
    fn has_no_answer(&self, selection: &ChatSelection) -> bool {
        !selection.params.local_only
            && self
                .request_provider_id(
                    selection.provider_id,
                    selection.provider,
                    &selection.model_id,
                )
                .is_ok()
            && !self.is_provider_ready(selection.provider_id, selection.provider)
            && !self.has_unreadable_key(selection.provider_id, selection.provider)
    }

    fn replace_unusable_default(&mut self) {
        let default = self.default_selection();
        if self.is_local_stand_in() || !self.default_may_give_way() || !self.has_no_answer(&default)
        {
            return;
        }
        let Some((provider_id, provider, model_id)) = self.first_configured_model_selection()
        else {
            return;
        };
        self.default_stand_in = StandIn::Unsaved;
        self.with_default_selection(|state| {
            state.set_active_model((provider_id, provider, model_id));
        });
        self.refresh_conversation_selection();
    }

    /// Lets an open chat without messages start with the stand-in. A chat with messages keeps its
    /// model, because its content must not go to another provider without a word.
    fn move_empty_chat_to_stand_in(&mut self) {
        // With a preset from its folder, the chat follows that preset and else the default.
        let is_empty_chat = self.active_tree.as_ref().is_some_and(|t| t.is_empty())
            && !self.is_folder_preset_chat();
        let active = self.active_selection();
        if !is_empty_chat
            || self.default_stand_in == StandIn::No
            || !active.is_factory_model()
            || !self.has_no_answer(&active)
        {
            return;
        }
        let default = self.default_selection();
        self.set_active_model((default.provider_id, default.provider, default.model_id));
        // It stays, whatever happens to the default. The first message records it on the chat.
        self.selection_follows_conversation = false;
    }

    fn set_active_model(&mut self, (provider_id, provider, model_id): CardModel) {
        self.fill_in_card(provider_id, CardSource::StandIn);
        self.active_scanned_url = None;
        self.active_provider = provider;
        self.active_model_id = model_id;
        self.active_endpoint = self.active_binding().current_endpoint(&self.providers);
    }

    /// Whether to keep the stand-in of this window although other preferences were loaded.
    ///
    /// They may only repeat the untouched default that the stand-in replaces, or carry a stand-in
    /// that another window chose. Neither is a choice of the user, so a local stand-in must not
    /// turn into a hosted one because of it.
    pub(crate) fn keeps_stand_in_over(&self, preferences: &AppPreferences) -> bool {
        if self.default_stand_in == StandIn::No {
            return false;
        }
        if preferences.active_model_is_stand_in {
            return self.is_local_stand_in();
        }
        preferences.active_provider == ProviderKind::Anthropic
            && preferences.active_model_id == DEFAULT_MODEL_ID
            && preferences.active_provider_id.is_none()
    }

    fn is_local_stand_in(&self) -> bool {
        let default = self.default_selection();
        self.default_stand_in != StandIn::No
            && (default.provider.is_local()
                || self.stays_local(default.provider_id, default.provider, &default.model_id))
    }

    /// Returns `true` once if a stand-in is in use and the preferences do not record it yet.
    pub(crate) fn take_unsaved_stand_in(&mut self) -> bool {
        let is_unsaved = self.default_stand_in == StandIn::Unsaved;
        if is_unsaved {
            self.default_stand_in = StandIn::Saved;
        }
        is_unsaved
    }

    /// Returns the model that the user can go back to from a stand-in: the original default, or
    /// from a local stand-in any hosted model that is ready.
    ///
    /// The offer ends for all chats once the user has chosen a model anywhere, because the default
    /// is their own choice from then on. Other chats keep the model they record.
    #[must_use]
    pub(crate) fn model_to_return_to(&self) -> Option<CardModel> {
        let default = self.default_selection();
        let is_on_stand_in = self.default_stand_in != StandIn::No
            && !self.active_model_chosen
            && !self.model_params.local_only
            && self.active_provider_id == default.provider_id
            && self.active_provider == default.provider
            && self.active_model_id == default.model_id;
        if !is_on_stand_in {
            return None;
        }
        let original = self
            .card_for_model(ProviderKind::Anthropic, DEFAULT_MODEL_ID)
            .filter(|card| self.is_provider_configured(card));
        if let Some(card) = original {
            return Some((Some(card.id), card.kind, DEFAULT_MODEL_ID.into()));
        }
        if !self.stays_local(default.provider_id, default.provider, &default.model_id) {
            return None;
        }
        self.first_ready_selection(|card| card.endpoint_class() == EndpointClass::Hosted)
    }

    /// Whether prompts to this model are known to stay on this computer or the local network.
    fn stays_local(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> bool {
        !is_ollama_cloud_model(kind, model_id)
            && self
                .card_for_status(provider_id, kind)
                .map_or(kind.is_local(), |card| {
                    card.endpoint_class() == EndpointClass::Local
                })
    }

    pub(crate) fn is_local_target(&self, target: &ArenaTarget) -> bool {
        self.stays_local(target.provider_id, target.provider_kind, &target.model_id)
    }

    /// Returns the card to describe to the user. This never decides where a prompt goes.
    fn card_for_status(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
    ) -> Option<&ProviderConfig> {
        self.providers
            .iter()
            .find(|c| c.kind == kind && provider_id.is_none_or(|id| c.id == id))
    }

    /// Returns the first model of a ready card that `accept` allows.
    pub(crate) fn first_ready_selection(
        &self,
        accept: impl Fn(&ProviderConfig) -> bool,
    ) -> Option<CardModel> {
        self.providers
            .iter()
            .filter(|card| accept(card) && self.is_provider_ready(Some(card.id), card.kind))
            .find_map(|card| Some((Some(card.id), card.kind, self.first_model_of(card)?)))
    }

    fn first_model_of(&self, card: &ProviderConfig) -> Option<String> {
        // A scanned server lists exactly what is installed. The built-in catalog does not, so a
        // server with nothing installed has no model to offer.
        if let Some(runtime) = self.online_runtime_of_card(card)
            && card.kind.is_local()
        {
            return runtime
                .models
                .iter()
                .find(|m| !is_ollama_cloud_model(card.kind, &m.id) && !m.supports_image_output)
                .map(|m| m.id.clone());
        }
        let listed = self.models_by_provider_id.get(&card.id);
        listed
            .and_then(|list| list.iter().find(|m| !m.supports_image_output))
            .or_else(|| {
                self.models.iter().find(|m| {
                    card.kind != ProviderKind::OpenAiCompatible
                        && m.provider_kind == card.kind
                        && !m.supports_image_output
                })
            })
            .map(|m| m.id.clone())
    }

    /// Resolves the default model for Quick Ask, see [`Self::resolve_quick_ask_default_model`].
    pub(crate) fn quick_ask_stand_in(&self) -> Option<CardModel> {
        let active = self.active_selection();
        if !active.is_factory_model()
            || !self.default_may_give_way()
            || !self.has_no_answer(&active)
        {
            return None;
        }
        if self.default_stand_in == StandIn::No {
            return self.first_configured_model_selection();
        }
        let default = self.default_selection();
        Some((default.provider_id, default.provider, default.model_id))
    }

    /// Returns the provider's configured name, or the name of its kind if it has no card.
    #[must_use]
    pub(crate) fn provider_label(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
    ) -> String {
        provider_id
            .and_then(|id| self.providers.iter().find(|c| c.id == id))
            .map_or_else(
                || kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            )
    }

    /// Whether this provider is not ready only because its saved key could not be read.
    pub(crate) fn has_unreadable_key(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
    ) -> bool {
        !self.is_provider_ready(provider_id, kind)
            && self.providers.iter().any(|card| {
                card.kind == kind
                    && provider_id.is_none_or(|id| card.id == id)
                    && self.unreadable_key_provider_ids.contains(&card.id)
            })
    }

    /// Returns `true` when requests to this provider are known to fail for want of a key or a
    /// running server.
    ///
    /// This is stricter than "not ready". A scan only looks at the usual local addresses, so a
    /// local provider with any other address is never seen online even while it works.
    #[must_use]
    pub(crate) fn is_provider_unusable(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
    ) -> bool {
        if self.is_provider_ready(provider_id, kind) || self.has_unreadable_key(provider_id, kind) {
            return false;
        }
        if !kind.is_local() {
            return true;
        }
        let is_scanned = self
            .card_for_status(provider_id, kind)
            .is_none_or(|c| is_same_endpoint(c.effective_base_url(), kind.default_base_url()));
        is_scanned && self.local_runtimes_probed
    }

    /// Explains why Chat cannot send with the selected model, or returns `None` when it can or
    /// while the stored providers and the scan have not reported yet.
    #[must_use]
    pub fn active_provider_setup_notice(&self) -> Option<String> {
        if !self.providers_loaded {
            return None;
        }
        let kind = self.active_provider;
        let label = self.provider_label(self.active_provider_id, kind);
        match self.active_request_provider_id() {
            Ok(_) => {}
            Err(ProviderChoiceError::StillLoading) => return None,
            // `repair_active_provider_id` also marks a removed provider as undecided.
            Err(error)
                if matches!(error, ProviderChoiceError::Unavailable(_))
                    || (matches!(error, ProviderChoiceError::NotSetUp(_))
                        && matches!(self.provider_id_before_repair, Some(Some(_)))) =>
            {
                return Some(format!(
                    "The {label} provider chosen for this model was removed or changed. Choose a model to continue."
                ));
            }
            Err(ProviderChoiceError::WouldLeaveDevice(_)) => {
                return Some(format!(
                    "This chat ran on this computer or your local network, but {label} is hosted now. Choose the model again to continue there."
                ));
            }
            Err(ProviderChoiceError::NotLocal(_)) => {
                return Some(format!(
                    "The Local Private preset does not use {label}, because its address is hosted. Switch model, or choose another preset."
                ));
            }
            Err(
                ProviderChoiceError::Unclear(_)
                | ProviderChoiceError::NotSetUp(_)
                | ProviderChoiceError::NoCard(_)
                | ProviderChoiceError::Unavailable(_),
            ) => {
                return Some(
                    "This model is not linked to a provider. Choose it again, or add its provider."
                        .to_owned(),
                );
            }
        }
        if self.has_unreadable_key(self.active_provider_id, kind) {
            return Some(format!(
                "Shale could not read a saved API key for {label}: the OS keychain is locked or not available. Unlock it and restart Shale, add the key again, or switch model."
            ));
        }
        if !self.is_provider_unusable(self.active_provider_id, kind) {
            return None;
        }
        Some(if kind.is_local() {
            if self.local_discovery_in_progress {
                return None;
            }
            format!("{label} is not running. Start it and rescan, or switch model.")
        } else if self.first_configured_model_selection().is_some() {
            format!("{label} has no API key. Add one, or switch model.")
        } else {
            "No model is ready yet. Choose a model or add an API key to start.".to_owned()
        })
    }

    /// Returns the Arena slots whose provider has no key or is not running.
    ///
    /// A slot without a clear card is not listed: it holds back only itself when Arena runs.
    #[must_use]
    pub(crate) fn unready_arena_targets(&self) -> Vec<ArenaTarget> {
        self.resolved_arena_targets()
            .into_iter()
            .filter(|t| self.is_arena_target_unready(t))
            .collect()
    }

    #[must_use]
    pub(crate) fn is_arena_target_unready(&self, target: &ArenaTarget) -> bool {
        self.request_provider_id(target.provider_id, target.provider_kind, &target.model_id)
            .is_ok()
            && self.is_provider_unusable(target.provider_id, target.provider_kind)
    }

    /// Returns the provider that a missing-key error names, for errors that carry only text.
    #[must_use]
    pub(crate) fn provider_named_in_missing_key_error(&self, error: &str) -> Option<ProviderKind> {
        self.providers
            .iter()
            .map(|c| c.kind)
            .find(|kind| error.contains(&format!("{}: {MISSING_KEY_ERROR}", kind.display_name())))
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{
        AppCommand, Conversation, ConversationTree, CoreEvent, DiscoveredRuntimeSummary, Message,
        MessageStatus, ModelInfo, ProviderConfig,
    };

    use super::*;

    const ANTHROPIC: ProviderKind = ProviderKind::Anthropic;
    const COMPATIBLE: ProviderKind = ProviderKind::OpenAiCompatible;
    const OLLAMA: ProviderKind = ProviderKind::Ollama;
    const OPENAI: ProviderKind = ProviderKind::OpenAi;

    /// A new window that knows the presets, but neither the providers nor the preferences.
    fn window_with_presets() -> ShaleUiState {
        let mut state = ShaleUiState::default();
        state.presets_loaded = true;
        state
    }

    fn providers_with_keys(cards: &[ProviderConfig], keys: &[ProviderKind]) -> CoreEvent {
        CoreEvent::ProvidersUpdated {
            providers: cards.to_vec(),
            configured_keys: keys.to_vec(),
            configured_provider_ids: cards
                .iter()
                .filter(|c| keys.contains(&c.kind))
                .map(|c| c.id)
                .collect(),
            session_only_provider_ids: Vec::new(),
        }
    }

    fn set_keys(state: &mut ShaleUiState, keys: &[ProviderKind]) {
        let event = providers_with_keys(&state.providers.clone(), keys);
        state.apply_core_event(event);
    }

    /// Ollama at its usual address, with these models installed.
    fn ollama(online: bool, model_ids: &[&str]) -> CoreEvent {
        let model = |id: &&str| ModelInfo {
            id: (*id).into(),
            display_name: (*id).into(),
            provider_kind: OLLAMA,
            context_window: 32_768,
            max_output_tokens: 4_096,
            supports_vision: Some(false),
            supports_tools: true,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        };
        CoreEvent::LocalRuntimesDiscovered {
            runtimes: vec![DiscoveredRuntimeSummary {
                preset_id: "ollama".into(),
                display_name: "Ollama".into(),
                kind: OLLAMA,
                base_url: "http://127.0.0.1:11434".into(),
                online,
                models: model_ids.iter().map(model).collect(),
                detected_server: None,
            }],
        }
    }

    fn started(keys: &[ProviderKind]) -> ShaleUiState {
        let mut state = window_with_presets();
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences::default(),
        });
        set_keys(&mut state, keys);
        state
    }

    /// Opens a new chat in this window, and with `is_answered` stores a first exchange in it.
    fn open_new_chat(state: &mut ShaleUiState, is_answered: bool) -> ConversationTree {
        let mut tree = ConversationTree::new(Conversation::new("Chat"));
        let request_id = state.begin_create_conversation();
        state.apply_core_event(CoreEvent::ConversationCreated {
            request_id: Some(request_id),
            tree: Box::new(tree.clone()),
        });
        if let Some(AppCommand::SetConversationSelection {
            preset_id,
            model,
            params,
            ..
        }) = state.bind_active_conversation()
        {
            tree.conversation_mut().preset_id = preset_id;
            tree.conversation_mut().model_binding = Some(model);
            tree.conversation_mut().model_params = Some(params);
        }
        if is_answered {
            let id = tree.conversation().id;
            let user = tree
                .insert_message(Message::user(id, None, "Private"))
                .expect("insert user");
            tree.insert_message(Message::assistant(
                id,
                Some(user),
                state.active_provider,
                &state.active_model_id,
                "Answer",
                MessageStatus::Complete,
            ))
            .expect("insert answer");
        }
        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(tree.clone()),
        });
        tree
    }

    fn model_of(state: &ShaleUiState) -> (ProviderKind, &str) {
        (state.active_provider, &state.active_model_id)
    }

    #[test]
    fn fallback_then_a_key_is_added_then_a_restart_keeps_the_chat_local() {
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
        let chat = open_new_chat(&mut state, true);
        let bound = chat.conversation().model_binding.clone().expect("binding");
        assert_eq!(bound.provider, OLLAMA);
        assert_eq!(bound.endpoint, Some(EndpointClass::Local));
        assert!(!bound.chosen_by_user);
        assert!(state.take_unsaved_stand_in(), "the first message saves it");
        assert!(!state.take_unsaved_stand_in());
        assert_eq!(state.model_to_return_to(), None);

        let keys = [OPENAI, ANTHROPIC];
        set_keys(&mut state, &keys);
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));

        // A restart or a new window, with the events in different orders and Ollama off or on.
        let saved = state.to_preferences();
        let stored = serde_json::to_string(&saved).expect("serialize");
        let preferences: AppPreferences = serde_json::from_str(&stored).expect("deserialize");
        let load = [
            CoreEvent::PreferencesLoaded { preferences },
            providers_with_keys(&state.providers, &keys),
            CoreEvent::ConversationLoaded {
                tree: Box::new(chat),
            },
        ];
        let orders = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for order in orders {
            for scan in [None, Some(false), Some(true)] {
                let mut state = window_with_presets();
                for index in order {
                    state.apply_core_event(load[index].clone());
                }
                if let Some(online) = scan {
                    state.apply_core_event(ollama(online, &["qwen3:8b"]));
                }
                let context = format!("{order:?} {scan:?}");
                assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"), "{context}");
                assert_eq!(state.quick_ask.provider, OLLAMA, "{context}");
                state.active_tree = None;
                state.restore_workspace_selection();
                assert_eq!(
                    model_of(&state),
                    (OLLAMA, "qwen3:8b"),
                    "{context}: new chat"
                );
                assert_eq!(state.to_preferences(), saved, "{context}");
            }
        }

        // One click goes back to the original default, for this chat and for new ones.
        let (provider_id, provider, model_id) = state.model_to_return_to().expect("a way back");
        assert_eq!((provider, model_id.as_str()), (ANTHROPIC, DEFAULT_MODEL_ID));
        state.select_model_with_provider(provider_id, provider, model_id);
        let Some(AppCommand::SetConversationSelection { model, .. }) =
            state.bind_active_conversation()
        else {
            panic!("the choice is saved on the chat");
        };
        assert!(model.chosen_by_user);
        assert_eq!(model.endpoint, Some(EndpointClass::Hosted));
        assert_eq!(state.active_request_provider_id(), Ok(provider_id));
        assert_eq!(state.model_to_return_to(), None);
        assert!(!state.to_preferences().active_model_is_stand_in);
    }

    #[test]
    fn a_local_stand_in_offers_any_hosted_model_and_can_be_kept() {
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        set_keys(&mut state, &[OPENAI]);
        // A window opened after the key was added chose a hosted stand-in and saved it.
        let preferences = started(&[OPENAI]).to_preferences();
        assert!(preferences.active_model_is_stand_in);
        state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
        assert_eq!(state.active_provider, OLLAMA);
        let (_, provider, _) = state.model_to_return_to().expect("offer");
        assert_eq!(provider, OPENAI);

        state.select_model_with_provider(state.active_provider_id, OLLAMA, "qwen3:8b");
        assert_eq!(state.model_to_return_to(), None);
        assert!(!state.to_preferences().active_model_is_stand_in);
        state.apply_core_event(ollama(false, &[]));
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
    }

    #[test]
    fn a_choice_in_one_chat_ends_the_offer_in_every_chat_but_changes_no_other_model() {
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        let first = open_new_chat(&mut state, true);
        open_new_chat(&mut state, true);
        set_keys(&mut state, &[ANTHROPIC]);
        let (provider_id, provider, model_id) = state.model_to_return_to().expect("offer");
        state.select_model_with_provider(provider_id, provider, model_id);

        state.apply_core_event(CoreEvent::ConversationLoaded {
            tree: Box::new(first),
        });
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
        assert_eq!(state.model_to_return_to(), None);
    }

    #[test]
    fn a_key_that_cannot_be_read_is_not_a_missing_key() {
        let mut state = window_with_presets();
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences::default(),
        });
        let anthropic = state
            .providers
            .iter()
            .find(|c| c.kind == ANTHROPIC)
            .map(|c| c.id)
            .expect("Anthropic card");
        state.apply_core_event(CoreEvent::ProviderKeysUnreadable {
            provider_ids: vec![anthropic],
        });
        set_keys(&mut state, &[]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        open_new_chat(&mut state, false);
        assert_eq!(model_of(&state), (ANTHROPIC, DEFAULT_MODEL_ID));
        assert_eq!(state.quick_ask.provider, ANTHROPIC);
        assert!(!state.to_preferences().active_model_is_stand_in);
        assert!(!state.is_provider_unusable(Some(anthropic), ANTHROPIC));
        let notice = state.active_provider_setup_notice().expect("notice");
        assert!(notice.contains("could not read"), "{notice}");

        // The keychain answers. With the key, nothing has changed.
        let mut with_key = state.clone();
        with_key.apply_core_event(CoreEvent::ProviderKeysUnreadable {
            provider_ids: Vec::new(),
        });
        set_keys(&mut with_key, &[ANTHROPIC]);
        assert_eq!(model_of(&with_key), (ANTHROPIC, DEFAULT_MODEL_ID));
        assert_eq!(with_key.active_provider_setup_notice(), None);

        // Without one, the key is really missing.
        state.apply_core_event(CoreEvent::ProviderKeysUnreadable {
            provider_ids: Vec::new(),
        });
        set_keys(&mut state, &[]);
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
    }

    #[test]
    fn a_chat_that_ran_on_an_edited_local_address_asks_before_it_is_hosted_again() {
        let mut card = ProviderConfig::for_kind(COMPATIBLE);
        card.id = ProviderId::new();
        let at = |url: &str| {
            let mut card = card.clone();
            card.base_url = url.into();
            providers_with_keys(&[card], &[])
        };
        let hosted = "https://api.example.com/v1";
        let mut state = started(&[]);
        state.apply_core_event(at(hosted));
        state.select_model_with_provider(Some(card.id), COMPATIBLE, "mine");
        // The chat starts with the default. Nobody picks a model in it.
        state.restore_workspace_selection();
        let chat = open_new_chat(&mut state, true);
        let bound = chat.conversation().model_binding.clone().expect("binding");
        assert!(!bound.chosen_by_user);
        assert_eq!(bound.endpoint, Some(EndpointClass::Hosted));

        // The engine reports the turn that ran on the local address.
        state.apply_core_event(at("http://127.0.0.1:8000/v1"));
        assert_eq!(state.active_request_provider_id(), Ok(Some(card.id)));
        let mut conversation = chat.conversation().clone();
        conversation.model_binding = Some(shale_core::ModelBinding {
            endpoint: Some(EndpointClass::Local),
            ..bound
        });
        state.apply_core_event(CoreEvent::ConversationUpdated { conversation });

        state.apply_core_event(at(hosted));
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::WouldLeaveDevice(COMPATIBLE))
        );
        state.select_model_with_provider(Some(card.id), COMPATIBLE, "mine");
        assert_eq!(state.active_request_provider_id(), Ok(Some(card.id)));
    }

    #[test]
    fn a_preset_that_names_the_stand_in_is_a_choice() {
        for has_open_chat in [false, true] {
            let mut state = started(&[]);
            state.apply_core_event(ollama(true, &["qwen3:8b"]));
            if has_open_chat {
                open_new_chat(&mut state, true);
            }
            let mut preset = state.presets[0].clone();
            preset.default_provider = Some(OLLAMA);
            preset.default_model = Some("qwen3:8b".into());
            state.apply_preset(&preset);
            set_keys(&mut state, &[ANTHROPIC]);
            assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
            assert_eq!(state.model_to_return_to(), None);
            let saved = state.to_preferences();
            assert_eq!(saved.active_model_id, "qwen3:8b");
            assert!(!saved.active_model_is_stand_in);
        }
    }

    #[test]
    fn a_hosted_stand_in_stays_until_its_own_key_is_gone() {
        let mut state = started(&[OPENAI]);
        assert_eq!(state.active_provider, OPENAI);
        let stand_in = state.active_model_id.clone();
        assert!(state.to_preferences().active_model_is_stand_in);

        // The engine repeats the stored preferences, which do not know the stand-in yet.
        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences::default(),
        });
        assert_eq!(model_of(&state), (OPENAI, stand_in.as_str()));

        set_keys(&mut state, &[ANTHROPIC, OPENAI]);
        assert_eq!(model_of(&state), (OPENAI, stand_in.as_str()));
        assert!(state.model_to_return_to().is_some());

        // Nothing local is involved, so the default moves on.
        set_keys(&mut state, &[ANTHROPIC]);
        assert_eq!(state.active_provider, ANTHROPIC);
    }

    #[test]
    fn a_chosen_model_is_never_replaced() {
        let mut state = started(&[ANTHROPIC, OPENAI]);
        // Also if the user picked exactly the model a new installation starts with.
        state.select_model(ANTHROPIC, DEFAULT_MODEL_ID);
        set_keys(&mut state, &[OPENAI]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        assert_eq!(model_of(&state), (ANTHROPIC, DEFAULT_MODEL_ID));
        assert_eq!(state.quick_ask.provider, ANTHROPIC);
        let notice = state.active_provider_setup_notice().expect("notice");
        assert!(notice.contains("has no API key"), "{notice}");

        state.select_model(OLLAMA, "qwen3:8b");
        state.apply_core_event(ollama(false, &[]));
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
        assert_eq!(state.quick_ask.provider, OLLAMA);
        let notice = state.active_provider_setup_notice().expect("notice");
        assert!(notice.contains("is not running"), "{notice}");

        // A scan never looks at another address, so its silence proves nothing.
        for card in &mut state.providers {
            if card.kind == OLLAMA {
                card.base_url = "http://gpu-box.local:11434".into();
            }
        }
        assert_eq!(state.active_provider_setup_notice(), None);
    }

    #[test]
    fn a_removed_provider_is_not_replaced() {
        for kind in [COMPATIBLE, ANTHROPIC] {
            let mut card = ProviderConfig::for_kind(kind);
            card.id = ProviderId::new();
            card.base_url = "http://127.0.0.1:8000/v1".into();
            let mut state = started(&[OPENAI]);
            let without = state.providers.clone();
            let mut cards = without.clone();
            cards.push(card.clone());
            state.apply_core_event(providers_with_keys(&cards, &[OPENAI, ANTHROPIC]));
            state.select_model_with_provider(Some(card.id), kind, "mine");
            state.apply_core_event(providers_with_keys(&without, &[OPENAI, ANTHROPIC]));
            assert_eq!(model_of(&state), (kind, "mine"));
            assert_eq!(state.quick_ask.provider, kind);
            assert!(state.active_request_provider_id().is_err());
            let notice = state.active_provider_setup_notice().expect("notice");
            assert!(notice.contains("removed"), "{notice}");
        }
    }

    #[test]
    fn nothing_is_replaced_before_keys_and_preferences_are_known() {
        let mut state = window_with_presets();
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        assert_eq!(state.active_provider_setup_notice(), None);
        set_keys(&mut state, &[]);
        assert_eq!(state.active_provider, ANTHROPIC);

        state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: ProviderKind::Google,
                active_model_id: "gemini-chosen".into(),
                ..AppPreferences::default()
            },
        });
        assert_eq!(model_of(&state), (ProviderKind::Google, "gemini-chosen"));
    }

    #[test]
    fn only_installed_models_stand_in() {
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &[]));
        assert_eq!(state.active_provider, ANTHROPIC);
        // Ollama forwards this one to its hosted service.
        state.apply_core_event(ollama(true, &["gpt-oss:120b-cloud"]));
        assert_eq!(state.active_provider, ANTHROPIC);
        state.apply_core_event(ollama(true, &["gpt-oss:120b-cloud", "qwen3:8b"]));
        assert_eq!(model_of(&state), (OLLAMA, "qwen3:8b"));
    }

    #[test]
    fn only_a_chat_without_messages_takes_the_stand_in() {
        for is_answered in [false, true] {
            let mut state = started(&[ANTHROPIC]);
            open_new_chat(&mut state, is_answered);
            set_keys(&mut state, &[OPENAI]);
            let expected = if is_answered { ANTHROPIC } else { OPENAI };
            assert_eq!(state.active_provider, expected);
            assert_eq!(state.to_preferences().active_provider, OPENAI);
        }
    }

    #[test]
    fn a_local_chat_asks_once_its_card_points_to_a_hosted_address() {
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &["qwen3:8b"]));
        open_new_chat(&mut state, true);
        let mut cards = state.providers.clone();
        for card in &mut cards {
            if card.kind == OLLAMA {
                card.base_url = "https://ollama.example.com".into();
            }
        }
        state.apply_core_event(providers_with_keys(&cards, &[]));
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::WouldLeaveDevice(OLLAMA))
        );
        assert!(state.active_provider_setup_notice().is_some());

        state.select_model_with_provider(state.active_provider_id, OLLAMA, "qwen3:8b");
        assert!(state.active_request_provider_id().is_ok());
    }

    #[test]
    fn an_all_local_arena_gains_no_hosted_column_by_itself() {
        let is_local = |state: &ShaleUiState| {
            state
                .arena_slots
                .iter()
                .all(|slot| slot.provider_kind == OLLAMA)
        };
        let mut state = started(&[]);
        state.apply_core_event(ollama(true, &["qwen3:8b", "llama3.2"]));
        assert!(is_local(&state));
        set_keys(&mut state, &[OPENAI]);
        assert!(is_local(&state));
        state.apply_core_event(ollama(false, &[]));
        assert!(is_local(&state));
        assert_eq!(
            state.unready_arena_targets().len(),
            state.arena_slots.len(),
            "Run waits for the server"
        );
    }
}
