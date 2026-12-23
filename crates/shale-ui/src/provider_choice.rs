//! Links models to provider cards for the pickers, Arena and outgoing requests.
//!
//! The rule itself is [`shale_core::resolve_provider_card`]. The UI also knows which card lists
//! which model, and uses that only when it leaves a single answer. Everything else stays without
//! an ID, and the request is held back until the user chooses.

use shale_core::{
    EndpointClass, ProviderChoiceError, ProviderConfig, ProviderId, ProviderKind,
    only_card_of_kind, resolve_provider_card,
};

use crate::state::{ShaleUiState, normalize_endpoint_url};

impl ShaleUiState {
    /// Returns whether the model is known to be served by `card`.
    fn card_lists_model(&self, card: &ProviderConfig, model_id: &str) -> bool {
        if self
            .models_by_provider_id
            .get(&card.id)
            .is_some_and(|list| list.iter().any(|m| m.id == model_id))
        {
            return true;
        }
        self.discovered_runtimes.iter().any(|r| {
            r.online
                && r.kind == card.kind
                && r.models.iter().any(|m| m.id == model_id)
                && normalize_endpoint_url(&r.base_url)
                    == normalize_endpoint_url(card.effective_base_url())
        })
    }

    /// Returns the one card of `kind` that lists the model.
    ///
    /// A card whose models are not loaded yet might list it too, so it counts as a second answer.
    fn card_listing_model(&self, kind: ProviderKind, model_id: &str) -> Option<&ProviderConfig> {
        let mut candidates = self.providers.iter().filter(|c| {
            c.kind == kind
                && c.has_endpoint()
                && (self.card_lists_model(c, model_id)
                    || !self.models_by_provider_id.contains_key(&c.id))
        });
        let card = candidates.next()?;
        (candidates.next().is_none() && self.card_lists_model(card, model_id)).then_some(card)
    }

    /// Returns the card a model of `kind` belongs to, or `None` if that is unclear.
    #[must_use]
    pub fn card_for_model(&self, kind: ProviderKind, model_id: &str) -> Option<&ProviderConfig> {
        if let Some(card) = self.card_listing_model(kind, model_id) {
            return Some(card);
        }
        let card = only_card_of_kind(&self.providers, kind)?;
        // A scan can find a server on this machine that has no card. Its models are in the
        // catalog, but no card lists them. They must not be linked to a hosted card.
        let may_be_a_scanned_server = kind == ProviderKind::OpenAiCompatible
            && card.endpoint_class() == EndpointClass::Hosted
            && !self.card_lists_model(card, model_id)
            && self
                .models
                .iter()
                .any(|m| m.provider_kind == kind && m.id == model_id);
        (!may_be_a_scanned_server).then_some(card)
    }

    /// Returns the cards under which a picker offers a catalog model that no card lists.
    ///
    /// Models of a built-in kind exist on every card of that kind, so each card gets its own
    /// entry. If this returns nothing, the picker shows the model without a card.
    pub(crate) fn cards_offering_model(
        &self,
        kind: ProviderKind,
        model_id: &str,
    ) -> Vec<&ProviderConfig> {
        if let Some(card) = self.card_for_model(kind, model_id) {
            return vec![card];
        }
        self.providers
            .iter()
            .filter(|c| c.kind == kind && kind != ProviderKind::OpenAiCompatible)
            .collect()
    }

    /// Decides which card a request goes to. All requests of the UI use this.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose. Nothing may be sent then.
    pub fn request_provider_id(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        // Until the engine has reported the stored cards, only the engine can decide. It applies
        // the same rule and returns the prompt if the card is unclear.
        if !self.providers_loaded || !self.providers.iter().any(|c| c.kind == kind) {
            return Ok(provider_id);
        }
        let named = provider_id.and_then(|id| self.providers.iter().find(|c| c.id == id));
        let card = match (provider_id, named) {
            (Some(_), Some(card)) if card.kind == kind => card,
            (None, _) => self
                .card_for_model(kind, model_id)
                .ok_or(ProviderChoiceError::Unclear(kind))?,
            // The ID was left behind by a model of another kind and says nothing about this one.
            (Some(_), Some(_)) => match self.card_listing_model(kind, model_id) {
                Some(card) => card,
                None => resolve_provider_card(&self.providers, provider_id, kind)?,
            },
            (Some(_), None) => resolve_provider_card(&self.providers, provider_id, kind)?,
        };
        Ok(Some(card.id))
    }

    /// [`Self::request_provider_id`] for the model selected in Chat.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose.
    pub fn active_request_provider_id(&self) -> Result<Option<ProviderId>, ProviderChoiceError> {
        self.request_provider_id(
            self.active_provider_id,
            self.active_provider,
            &self.active_model_id,
        )
    }

    /// [`Self::request_provider_id`] for the model selected in Quick Ask.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose.
    pub fn quick_ask_request_provider_id(&self) -> Result<Option<ProviderId>, ProviderChoiceError> {
        let quick_ask = &self.quick_ask;
        // The Chat selection helps only if it is the same model, not just the same kind.
        let chat_id = self.active_provider_id.filter(|_| {
            self.active_provider == quick_ask.provider && self.active_model_id == quick_ask.model_id
        });
        self.request_provider_id(
            quick_ask.provider_id.or(chat_id),
            quick_ask.provider,
            &quick_ask.model_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaColumn, ArenaSession, CoreEvent, DiscoveredRuntimeSummary, ModelInfo, ModelParams,
    };

    use super::*;

    const COMPATIBLE: ProviderKind = ProviderKind::OpenAiCompatible;
    const LOCAL_URL: &str = "http://127.0.0.1:8000/v1";
    const HOSTED_URL: &str = "https://api.example.com/v1";

    fn compatible_card(base_url: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base_url.to_owned(),
            ..ProviderConfig::for_kind(COMPATIBLE)
        }
    }

    fn model(id: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_owned(),
            provider_kind: COMPATIBLE,
            display_name: id.to_owned(),
            context_window: 8_192,
            max_output_tokens: 4_096,
            supports_vision: false,
            supports_tools: false,
            supports_reasoning: false,
            pricing: None,
        }
    }

    fn state_with(cards: &[&ProviderConfig]) -> ShaleUiState {
        let mut state = ShaleUiState::default();
        let mut providers = ProviderConfig::default_configs();
        providers.extend(cards.iter().map(|c| (*c).clone()));
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
        });
        state
    }

    fn list_models(state: &mut ShaleUiState, provider_id: Option<ProviderId>, model_id: &str) {
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id,
            provider: COMPATIBLE,
            models: vec![model(model_id)],
        });
    }

    #[test]
    fn two_compatible_cards_are_linked_by_their_models_in_either_order() {
        let local = compatible_card(LOCAL_URL);
        let hosted = compatible_card(HOSTED_URL);
        for cards in [[&local, &hosted], [&hosted, &local]] {
            let mut state = state_with(&cards);
            // The local list is not loaded, so the hosted card is not the only possible answer.
            list_models(&mut state, Some(hosted.id), "shared");
            assert_eq!(
                state.request_provider_id(None, COMPATIBLE, "shared"),
                Err(ProviderChoiceError::Unclear(COMPATIBLE))
            );

            list_models(&mut state, Some(local.id), "local-only");
            state.select_model(COMPATIBLE, "local-only");
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
            state.select_model(COMPATIBLE, "shared");
            assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));
            state.select_model(COMPATIBLE, "unlisted");
            assert_eq!(
                state.active_request_provider_id(),
                Err(ProviderChoiceError::Unclear(COMPATIBLE))
            );
        }
    }

    #[test]
    fn missing_id_keeps_working_with_a_single_card() {
        let hosted = compatible_card(HOSTED_URL);
        let state = state_with(&[&hosted]);
        assert_eq!(
            state.request_provider_id(None, COMPATIBLE, "typed-by-hand"),
            Ok(Some(hosted.id))
        );
        for &kind in ProviderKind::ALL.iter().filter(|k| **k != COMPATIBLE) {
            let id = state.request_provider_id(None, kind, "any").expect("card");
            assert!(
                state
                    .providers
                    .iter()
                    .any(|c| Some(c.id) == id && c.kind == kind)
            );
        }
    }

    #[test]
    fn every_card_of_a_built_in_kind_can_be_picked() {
        let second = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let mut state = state_with(&[&second]);
        state.models = vec![ModelInfo {
            provider_kind: ProviderKind::OpenAi,
            ..model("gpt")
        }];
        let cards: Vec<_> = state
            .providers
            .iter()
            .filter(|c| c.kind == ProviderKind::OpenAi)
            .map(|c| Some(c.id))
            .collect();
        assert_eq!(cards.len(), 2);
        let quick_ask: Vec<_> = state
            .quick_ask_model_options()
            .iter()
            .map(|o| o.provider_id)
            .collect();
        let chat: Vec<_> = state
            .model_picker_options()
            .iter()
            .map(|o| o.provider_id)
            .collect();
        assert_eq!(quick_ask, cards);
        assert_eq!(chat, cards);
    }

    #[test]
    fn scanned_server_without_a_card_is_never_linked_to_a_hosted_card() {
        let hosted = compatible_card(HOSTED_URL);
        // An additional window receives the scanned models, but not the scan result.
        for scan_result_received in [true, false] {
            let mut state = state_with(&[&hosted]);
            list_models(&mut state, None, "vllm-model");
            if scan_result_received {
                let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered {
                    runtimes: vec![DiscoveredRuntimeSummary {
                        preset_id: "vllm".into(),
                        display_name: "vLLM".into(),
                        kind: COMPATIBLE,
                        base_url: LOCAL_URL.into(),
                        online: true,
                        models: vec![model("vllm-model")],
                        detected_server: None,
                    }],
                });
            }
            let quick_ask = state.quick_ask_model_options();
            let quick_ask = quick_ask.iter().find(|o| o.model_id == "vllm-model");
            assert_eq!(quick_ask.expect("Quick Ask entry").provider_id, None);
            let chat = state.model_picker_options();
            let chat = chat.iter().find(|o| o.model_id == "vllm-model");
            assert_eq!(chat.expect("Chat entry").provider_id, None);

            // Chat is on the hosted card. Quick Ask must not borrow its ID.
            state.select_model_with_provider(Some(hosted.id), COMPATIBLE, "hosted-model");
            state.select_quick_ask_model(None, COMPATIBLE, "vllm-model");
            assert_eq!(
                state.quick_ask_request_provider_id(),
                Err(ProviderChoiceError::Unclear(COMPATIBLE))
            );
        }
    }

    #[test]
    fn arena_in_a_second_window_uses_the_cards_of_the_run() {
        let local = compatible_card(LOCAL_URL);
        let hosted = compatible_card(HOSTED_URL);
        for cards in [[&local, &hosted], [&hosted, &local]] {
            let mut state = state_with(&cards);
            let column = |provider_id| ArenaColumn {
                provider_id,
                ..ArenaColumn::new(COMPATIBLE, "same-name", ModelParams::default())
            };
            let started = |ids: [Option<ProviderId>; 2]| CoreEvent::ArenaStarted {
                session: Box::new(
                    ArenaSession::new("prompt", ids.map(column).to_vec()).expect("session"),
                ),
            };
            let ids = |state: &ShaleUiState| -> Vec<_> {
                let targets = state.resolved_arena_targets();
                targets.iter().map(|t| t.provider_id).collect()
            };

            let _ = state.apply_core_event(started([Some(local.id), Some(hosted.id)]));
            assert_eq!(ids(&state), [Some(local.id), Some(hosted.id)]);
            // Same models on other cards: the slots must follow.
            let _ = state.apply_core_event(started([Some(local.id), Some(local.id)]));
            assert_eq!(ids(&state), [Some(local.id), Some(local.id)]);
            assert_eq!(state.arena_slots[1].provider_id, Some(local.id));
            // A session saved before columns had IDs stays unclear instead of guessed.
            state.arena_slots.clear();
            let _ = state.apply_core_event(started([None, None]));
            assert_eq!(ids(&state), [None, None]);
        }
    }

    #[test]
    fn stale_id_of_another_kind_is_not_used_for_a_request() {
        let hosted = compatible_card(HOSTED_URL);
        let mut state = state_with(&[&hosted]);
        state.active_provider_id = Some(hosted.id);
        state.active_provider = ProviderKind::Ollama;
        state.active_model_id = "llama".into();
        let ollama = only_card_of_kind(&state.providers, ProviderKind::Ollama).map(|c| c.id);
        assert_eq!(state.active_request_provider_id(), Ok(ollama));

        state.active_provider_id = ollama;
        state.active_provider = COMPATIBLE;
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::Unavailable(COMPATIBLE))
        );
    }
}
