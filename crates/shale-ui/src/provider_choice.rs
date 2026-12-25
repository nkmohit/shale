//! Links models to provider cards for the pickers, Arena and outgoing requests.
//!
//! The rule itself is [`shale_core::resolve_provider_card`]. The UI also knows which card lists
//! which model and which local servers a scan found, and uses that only when it leaves a single
//! answer. Any other choice is stored as [`ProviderId::UNRESOLVED`], and the request is held back
//! until the user chooses.

use shale_core::{
    DiscoveredRuntimeSummary, EndpointClass, ProviderChoiceError, ProviderConfig, ProviderId,
    ProviderKind, ReplyPricing, endpoint_class, only_card_of_kind, resolve_provider_card,
};

use crate::provider_routing::CardSource;
use crate::state::ShaleUiState;

/// Returns whether two endpoint URLs reach the same server.
///
/// `localhost` and `127.0.0.1` are the same machine, and a trailing `/v1` names the same server.
pub(crate) fn is_same_endpoint(a: &str, b: &str) -> bool {
    normalize_endpoint_url(a) == normalize_endpoint_url(b)
}

fn normalize_endpoint_url(url: &str) -> String {
    let url = url.trim().trim_end_matches('/').to_ascii_lowercase();
    let url = url.strip_suffix("/v1").unwrap_or(&url);
    if let Some((scheme, rest)) = url.split_once("://")
        && let Some(tail) = rest.strip_prefix("localhost")
        && (tail.is_empty() || tail.starts_with([':', '/']))
    {
        return format!("{scheme}://127.0.0.1{tail}");
    }
    url.to_owned()
}

/// Returns whether a scan result is the server that requests to `card` reach.
fn is_runtime_of_card(runtime: &DiscoveredRuntimeSummary, card: &ProviderConfig) -> bool {
    let address = match runtime.base_url.trim() {
        "" => runtime.kind.default_base_url(),
        url => url,
    };
    runtime.kind == card.kind
        && !address.is_empty()
        && is_same_endpoint(address, card.effective_base_url())
}

impl ShaleUiState {
    /// Returns the running server that the last scan found at the address of `card`.
    pub(crate) fn online_runtime_of_card(
        &self,
        card: &ProviderConfig,
    ) -> Option<&DiscoveredRuntimeSummary> {
        self.discovered_runtimes
            .iter()
            .find(|r| r.online && is_runtime_of_card(r, card))
    }

    /// Returns the card for a server that a scan found, if the user has set one up.
    pub(crate) fn card_of_runtime(
        &self,
        runtime: &DiscoveredRuntimeSummary,
    ) -> Option<&ProviderConfig> {
        self.providers
            .iter()
            .find(|card| is_runtime_of_card(runtime, card))
    }

    /// Returns whether the model is known to be served by `card`.
    fn card_lists_model(&self, card: &ProviderConfig, model_id: &str) -> bool {
        self.models_by_provider_id
            .get(&card.id)
            .is_some_and(|list| list.iter().any(|m| m.id == model_id))
            || self
                .online_runtime_of_card(card)
                .is_some_and(|r| r.models.iter().any(|m| m.id == model_id))
    }

    /// Returns whether a scan found the model only on servers other than that of `card`.
    pub(crate) fn is_model_of_another_server(&self, card: &ProviderConfig, model_id: &str) -> bool {
        // Runtimes first: they rule out hosted kinds without a search in their long model lists.
        self.discovered_runtimes
            .iter()
            .any(|r| r.online && r.kind == card.kind && r.models.iter().any(|m| m.id == model_id))
            && !self.card_lists_model(card, model_id)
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
        // The model may be meant to run on a scanned server that has no card. Such a request may
        // go to no other card, local or hosted.
        let is_on_server_without_card = self.discovered_runtimes.iter().any(|r| {
            r.online
                && r.kind == kind
                && r.models.iter().any(|m| m.id == model_id)
                && self.card_of_runtime(r).is_none()
        });
        if is_on_server_without_card {
            return None;
        }
        if let Some(card) = self.card_listing_model(kind, model_id) {
            return Some(card);
        }
        let card = only_card_of_kind(&self.providers, kind)?;
        // Additional windows receive the models of a scan, but not the addresses. A model in the
        // catalog that the only card does not list may come from such a server.
        let may_be_of_another_server = kind == ProviderKind::OpenAiCompatible
            && !self.card_lists_model(card, model_id)
            && self
                .models
                .iter()
                .any(|m| m.provider_kind == kind && m.id == model_id);
        (!may_be_of_another_server).then_some(card)
    }

    /// [`Self::card_for_model`] for a stored model that has no provider ID.
    pub(crate) fn card_for_unnamed_model(
        &self,
        kind: ProviderKind,
        model_id: &str,
    ) -> Option<&ProviderConfig> {
        self.card_for_model(kind, model_id)
            .filter(|card| card.accepts_unnamed_requests())
    }

    /// Returns the ID to store when the user picks a model, given the card the picker showed.
    ///
    /// An unclear card is stored as [`ProviderId::UNRESOLVED`] and not as a missing ID. After a
    /// restart the scan result is gone, and a missing ID would then fall to the only card left.
    /// That also holds if there is no card yet. Only built-in kinds have a default address that
    /// requests without a card can use.
    pub(crate) fn picked_provider_id(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> Option<ProviderId> {
        let uses_default_address = kind != ProviderKind::OpenAiCompatible
            && !self.providers.iter().any(|c| c.kind == kind);
        if provider_id.is_some() || uses_default_address {
            return provider_id;
        }
        Some(
            self.card_for_model(kind, model_id)
                // The scan result may have changed since the picker showed the model.
                .filter(|c| c.accepts_unnamed_requests() || self.card_lists_model(c, model_id))
                .map_or(ProviderId::UNRESOLVED, |c| c.id),
        )
    }

    /// Returns the address to store with a pick that names no card: that of the one scanned
    /// server without a card that offers the model.
    pub(crate) fn scanned_url_of_pick(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> Option<String> {
        if provider_id.is_some_and(|id| id != ProviderId::UNRESOLVED) {
            return None;
        }
        let mut servers = self.discovered_runtimes.iter().filter(|r| {
            r.online
                && r.kind == kind
                && r.models.iter().any(|m| m.id == model_id)
                && self.card_of_runtime(r).is_none()
        });
        let server = servers.next()?;
        (servers.next().is_none() && !server.base_url.trim().is_empty())
            .then(|| server.base_url.clone())
    }

    /// Returns the one local card that now has the address of a scanned server.
    pub(crate) fn card_at_scanned_url(&self, kind: ProviderKind, url: &str) -> Option<ProviderId> {
        let mut cards = self.providers.iter().filter(|c| {
            c.kind == kind
                && c.endpoint_class() == EndpointClass::Local
                && is_same_endpoint(url, c.effective_base_url())
        });
        match (cards.next(), cards.next()) {
            (Some(card), None) => Some(card.id),
            _ => None,
        }
    }

    /// Links a selection from a scanned server to the card that now has the saved address. This
    /// covers the active selection and the default for new chats.
    ///
    /// Until there is such a card, the selection stays undecided and requests are refused.
    pub(crate) fn link_scanned_selection(&mut self) {
        if !self.providers_loaded {
            return;
        }
        let linked = |id: Option<ProviderId>, kind: ProviderKind, url: Option<&str>| {
            let names_a_card = id.is_some_and(|id| id != ProviderId::UNRESOLVED);
            url.filter(|_| !names_a_card)
                .and_then(|url| self.card_at_scanned_url(kind, url))
        };
        let active = linked(
            self.active_provider_id,
            self.active_provider,
            self.active_scanned_url.as_deref(),
        );
        let workspace = self
            .workspace_selection
            .as_ref()
            .and_then(|w| linked(w.provider_id, w.provider, w.scanned_url.as_deref()));
        if active.is_some() {
            self.fill_in_card(active, CardSource::ScannedServer);
            self.active_scanned_url = None;
        }
        if let Some(selection) = &mut self.workspace_selection
            && workspace.is_some()
        {
            selection.provider_id = workspace;
            selection.scanned_url = None;
            selection.provider_id_is_exact = true;
            selection.model_was_picked = true;
            selection.provider_id_before_repair = None;
        }
    }

    /// Whether "Local Private" is in force and `kind` is a local runtime, so that a hosted address
    /// would break the promise of the preset. For models that the user picked beside the chat: an
    /// Arena column or a Quick Ask model. The chat itself must stay local with every kind.
    pub(crate) fn must_stay_local(&self, kind: ProviderKind) -> bool {
        kind.is_local() && self.model_params.local_only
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
            .filter(|c| {
                c.kind == kind
                    && kind != ProviderKind::OpenAiCompatible
                    && !self.is_model_of_another_server(c, model_id)
            })
            .collect()
    }

    /// Decides which card the request of an Arena column goes to. Chat and Quick Ask use the same
    /// rule.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose. Nothing may be sent then.
    pub fn request_provider_id(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        self.card_for_request(provider_id, kind, model_id, self.must_stay_local(kind))
    }

    pub(crate) fn card_for_request(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
        must_stay_local: bool,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        if !self.is_everything_loaded() {
            return Err(ProviderChoiceError::StillLoading);
        }
        if provider_id == Some(ProviderId::UNRESOLVED) {
            return Err(ProviderChoiceError::NotSetUp(kind));
        }
        if !self.providers.iter().any(|c| c.kind == kind) {
            // Built-in kinds have a default address, custom endpoints have none.
            return if kind == ProviderKind::OpenAiCompatible {
                Err(ProviderChoiceError::NoCard(kind))
            } else if must_stay_local
                && endpoint_class(kind.default_base_url()) == EndpointClass::Hosted
            {
                Err(ProviderChoiceError::NotLocal(kind))
            } else {
                Ok(provider_id)
            };
        }
        let named = provider_id.and_then(|id| self.providers.iter().find(|c| c.id == id));
        let card = match (provider_id, named) {
            (Some(_), Some(card)) if card.kind == kind => card,
            (None, _) => self
                .card_for_model(kind, model_id)
                .ok_or(ProviderChoiceError::Unclear(kind))?,
            // The ID was left behind by a model of another kind and says nothing about this one.
            // A custom endpoint is never guessed from it, not even if it lists the model.
            (Some(_), Some(_)) if kind != ProviderKind::OpenAiCompatible => {
                match self.card_listing_model(kind, model_id) {
                    Some(card) => card,
                    None => resolve_provider_card(&self.providers, provider_id, kind)?,
                }
            }
            (Some(_), _) => resolve_provider_card(&self.providers, provider_id, kind)?,
        };
        if must_stay_local && card.endpoint_class() == EndpointClass::Hosted {
            return Err(ProviderChoiceError::NotLocal(kind));
        }
        if provider_id != Some(card.id) && !card.accepts_unnamed_requests() {
            return Err(ProviderChoiceError::Unclear(kind));
        }
        Ok(Some(card.id))
    }

    /// Returns the price of a request on the card it would go to, or `None` if the usual price
    /// of the model applies.
    pub(crate) fn request_pricing(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> Option<ReplyPricing> {
        match self.request_provider_id(provider_id, kind, model_id) {
            Ok(id) => match id.and_then(|id| self.providers.iter().find(|c| c.id == id)) {
                Some(card) => card.reply_pricing(model_id, &self.provider_prices),
                // Without a card, the request goes to the default address of the kind.
                None => ProviderConfig::for_kind(kind).reply_pricing(model_id, &[]),
            },
            // Nobody knows yet which server will answer.
            Err(_) if ProviderConfig::for_kind(kind).accepts_user_price() => {
                Some(ReplyPricing::Unknown)
            }
            Err(_) => None,
        }
    }

    /// Returns the input and output price of `card` as text for its form, empty if none is set.
    pub(crate) fn provider_price_texts(&self, card: &ProviderConfig) -> [String; 2] {
        self.provider_prices
            .iter()
            .find(|price| price.applies_to(card))
            .map_or_else(Default::default, |price| {
                [
                    price.rates.input_per_million_usd.to_string(),
                    price.rates.output_per_million_usd.to_string(),
                ]
            })
    }

    /// Whether a request is known to cost nothing, so that the budget does not matter for it.
    pub(crate) fn is_free_request(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
        model_id: &str,
    ) -> bool {
        match self.request_pricing(provider_id, kind, model_id) {
            Some(pricing) => pricing.is_free(),
            // OpenRouter marks the variants that it does not charge for.
            None => {
                kind == ProviderKind::OpenRouter
                    && model_id.trim().to_ascii_lowercase().ends_with(":free")
            }
        }
    }

    /// [`Self::request_provider_id`] for the model selected in Chat.
    ///
    /// Like the engine, also holds back an open chat that ran locally if its card is hosted now
    /// and the user has not picked it for this chat.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose.
    pub fn active_request_provider_id(&self) -> Result<Option<ProviderId>, ProviderChoiceError> {
        let provider_id = self.card_for_request(
            self.active_provider_id,
            self.active_provider,
            &self.active_model_id,
            self.model_params.local_only,
        )?;
        let card = self.providers.iter().find(|c| Some(c.id) == provider_id);
        if self.active_tree.is_some()
            && let Some(card) = card
            && !self.active_binding().may_continue_on(card)
        {
            return Err(ProviderChoiceError::WouldLeaveDevice(card.kind));
        }
        Ok(provider_id)
    }

    /// [`Self::request_provider_id`] for the model selected in Quick Ask.
    ///
    /// # Errors
    /// Returns [`ProviderChoiceError`] if the user has to choose.
    pub fn quick_ask_request_provider_id(&self) -> Result<Option<ProviderId>, ProviderChoiceError> {
        let quick_ask = &self.quick_ask;
        // The Chat selection helps only if it is the same model, not just the same kind.
        let chat = self.selection_outside_chats();
        let chat_id = chat
            .provider_id
            .filter(|_| self.quick_ask_uses_chat_model());
        let must_stay_local = if self.quick_ask_uses_chat_model() {
            chat.params.local_only
        } else {
            self.must_stay_local(quick_ask.provider)
        };
        self.card_for_request(
            quick_ask.provider_id.or(chat_id),
            quick_ask.provider,
            &quick_ask.model_id,
            must_stay_local,
        )
    }
}

#[cfg(test)]
mod tests {
    use shale_core::{
        ArenaColumn, ArenaSession, CoreEvent, DiscoveredRuntimeSummary, LOCAL_PRIVATE_PRESET_ID,
        ModelInfo, ModelParams,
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
            supports_vision: Some(false),
            supports_tools: false,
            supports_reasoning: false,
            supports_image_output: false,
            pricing: None,
        }
    }

    fn state_with(cards: &[&ProviderConfig]) -> ShaleUiState {
        let mut state = ShaleUiState::loaded();
        let mut providers = ProviderConfig::default_configs();
        providers.extend(cards.iter().map(|c| (*c).clone()));
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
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
    fn free_openrouter_variants_and_local_runtimes_skip_the_budget_question() {
        let state = state_with(&[]);
        for (kind, model_id, is_free) in [
            (ProviderKind::OpenRouter, "deepseek/deepseek-r1:free", true),
            (ProviderKind::OpenRouter, "deepseek/deepseek-r1", false),
            (
                ProviderKind::OpenRouter,
                "deepseek/deepseek-r1:freeform",
                false,
            ),
            (ProviderKind::OpenAi, "gpt-6.2-sol", false),
            (ProviderKind::Ollama, "qwen4:35b-a3b", true),
            (ProviderKind::Ollama, "glm-5:cloud", false),
        ] {
            assert_eq!(
                state.is_free_request(None, kind, model_id),
                is_free,
                "{kind:?} {model_id}"
            );
        }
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
            assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
            assert_eq!(
                state.active_request_provider_id(),
                Err(ProviderChoiceError::NotSetUp(COMPATIBLE))
            );
        }
    }

    #[test]
    fn missing_id_keeps_working_with_a_single_card() {
        let local = compatible_card(LOCAL_URL);
        let state = state_with(&[&local]);
        assert_eq!(
            state.request_provider_id(None, COMPATIBLE, "typed-by-hand"),
            Ok(Some(local.id))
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
                Err(ProviderChoiceError::NotSetUp(COMPATIBLE))
            );
        }
    }

    fn scanned(kind: ProviderKind, base_url: &str, model_id: &str) -> DiscoveredRuntimeSummary {
        DiscoveredRuntimeSummary {
            preset_id: "scanned".into(),
            display_name: format!("Server at {base_url}"),
            kind,
            base_url: base_url.into(),
            online: true,
            models: vec![ModelInfo {
                provider_kind: kind,
                ..model(model_id)
            }],
            detected_server: None,
        }
    }

    /// Reports a scan as the engine does: the models of each server, then all servers.
    fn scan(state: &mut ShaleUiState, runtimes: Vec<DiscoveredRuntimeSummary>) {
        for runtime in &runtimes {
            let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
                provider_id: None,
                provider: runtime.kind,
                models: runtime.models.clone(),
            });
        }
        let _ = state.apply_core_event(CoreEvent::LocalRuntimesDiscovered { runtimes });
    }

    /// Picks a model as the model picker does.
    fn pick(state: &mut ShaleUiState, model_id: &str) {
        let options = state.model_picker_options();
        let option = options.iter().find(|o| o.model_id == model_id);
        let option = option.expect("model is offered");
        assert_eq!(option.status_label, "Local · Online");
        state.select_model_with_provider(option.provider_id, option.provider, model_id);
    }

    #[test]
    fn scanned_servers_without_a_card_are_refused_also_after_a_restart() {
        // The only card is hosted, on another machine, or a proxy on this one.
        for only_url in [HOSTED_URL, "https://gpu.lan/v1", "http://127.0.0.1:4000/v1"] {
            let only = compatible_card(only_url);
            for picked in ["llama-model", "vllm-model"] {
                let mut state = state_with(&[&only]);
                scan(
                    &mut state,
                    vec![
                        scanned(COMPATIBLE, "http://127.0.0.1:8080/v1", "llama-model"),
                        scanned(COMPATIBLE, LOCAL_URL, "vllm-model"),
                    ],
                );
                // Neither server may take a default Arena column.
                assert!(
                    state
                        .default_arena_targets()
                        .iter()
                        .all(|t| t.provider_kind != COMPATIBLE || t.provider_id == Some(only.id))
                );
                pick(&mut state, picked);
                let refused = Err(ProviderChoiceError::NotSetUp(COMPATIBLE));
                assert_eq!(state.active_request_provider_id(), refused);
                assert_eq!(state.quick_ask_request_provider_id(), refused);

                let preferences = state.to_preferences();
                let mut restarted = state_with(&[&only]);
                let _ = restarted.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
                assert_eq!(restarted.active_model_id, picked);
                assert_eq!(restarted.active_request_provider_id(), refused);
                assert_eq!(restarted.quick_ask_request_provider_id(), refused);
            }
        }
    }

    fn restart(state: &ShaleUiState, providers: Vec<ProviderConfig>) -> ShaleUiState {
        let json = serde_json::to_string(&state.to_preferences()).expect("save");
        let mut restarted = ShaleUiState::loaded();
        set_providers(&mut restarted, providers);
        let _ = restarted.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: serde_json::from_str(&json).expect("load"),
        });
        restarted
    }

    fn set_providers(state: &mut ShaleUiState, providers: Vec<ProviderConfig>) {
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
        });
    }

    /// The user removed the empty OpenAI-compatible card that Shale ships with.
    #[test]
    fn model_scanned_while_no_card_exists_never_reaches_a_hosted_card() {
        let hosted = compatible_card(HOSTED_URL);
        let built_in: Vec<_> = ProviderConfig::default_configs()
            .into_iter()
            .filter(|c| c.kind != COMPATIBLE)
            .collect();
        let mut state = ShaleUiState::loaded();
        set_providers(&mut state, built_in.clone());
        scan(
            &mut state,
            vec![scanned(COMPATIBLE, LOCAL_URL, "vllm-model")],
        );
        assert!(
            state
                .default_arena_targets()
                .iter()
                .all(|t| t.provider_kind != COMPATIBLE)
        );
        pick(&mut state, "vllm-model");
        let refused = Err(ProviderChoiceError::NotSetUp(COMPATIBLE));
        assert_eq!(state.active_request_provider_id(), refused);
        assert_eq!(
            state.request_provider_id(None, COMPATIBLE, "vllm-model"),
            Err(ProviderChoiceError::NoCard(COMPATIBLE))
        );
        assert_eq!(state.active_scanned_url.as_deref(), Some(LOCAL_URL));

        // A hosted card is added, now or after a restart, and even lists a model of that name.
        let mut with_hosted = built_in;
        with_hosted.push(hosted.clone());
        let mut restarted = restart(&state, with_hosted.clone());
        set_providers(&mut state, with_hosted.clone());
        for state in [&mut state, &mut restarted] {
            list_models(state, Some(hosted.id), "vllm-model");
            assert_eq!(state.active_request_provider_id(), refused);
            assert_eq!(state.quick_ask_request_provider_id(), refused);
        }

        // A card with the saved address is the server that the user chose.
        let local = compatible_card("http://localhost:8000/v1/");
        with_hosted.push(local.clone());
        let mut linked = restart(&restarted, with_hosted);
        assert_eq!(linked.active_request_provider_id(), Ok(Some(local.id)));
        assert_eq!(linked.quick_ask_request_provider_id(), Ok(Some(local.id)));
        // From then on its ID counts, and removing it opens the question again.
        linked.providers.retain(|c| c.id != local.id);
        assert_eq!(
            linked.active_request_provider_id(),
            Err(ProviderChoiceError::Unavailable(COMPATIBLE))
        );
    }

    /// Older versions saved models of scanned servers without an ID and without an address.
    #[test]
    fn selection_of_an_older_version_without_an_id_never_reaches_a_hosted_card() {
        for kind in [COMPATIBLE, ProviderKind::Ollama] {
            let hosted = ProviderConfig {
                base_url: HOSTED_URL.into(),
                ..ProviderConfig::for_kind(kind)
            };
            let saved = serde_json::to_value(shale_core::AppPreferences {
                active_provider: kind,
                active_model_id: "vllm-model".into(),
                ..Default::default()
            })
            .expect("save");
            assert!(saved.get("active_scanned_url").is_none());
            let mut state = ShaleUiState::loaded();
            set_providers(&mut state, vec![hosted.clone()]);
            let _ = state.apply_core_event(CoreEvent::PreferencesLoaded {
                preferences: serde_json::from_value(saved).expect("load"),
            });
            let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
                provider_id: Some(hosted.id),
                provider: kind,
                models: vec![ModelInfo {
                    provider_kind: kind,
                    ..model("vllm-model")
                }],
            });
            let refused = Err(ProviderChoiceError::Unclear(kind));
            assert_eq!(state.active_request_provider_id(), refused);
            assert_eq!(state.quick_ask_request_provider_id(), refused);
        }
    }

    /// A picture names its model but no card. The card that made it can be gone.
    #[test]
    fn picture_of_a_removed_local_card_is_not_made_again_on_a_hosted_one() {
        let hosted = compatible_card(HOSTED_URL);
        for is_listed in [false, true] {
            let mut state = ShaleUiState::loaded();
            set_providers(&mut state, vec![hosted.clone()]);
            if is_listed {
                list_models(&mut state, Some(hosted.id), "gpt-image-local");
            }
            let picture = shale_core::Message::assistant(
                shale_core::ConversationId::new(),
                None,
                COMPATIBLE,
                "gpt-image-local",
                "",
                shale_core::MessageStatus::Complete,
            );
            state.active_provider = ProviderKind::Anthropic;
            state.active_model_id = "claude-opus-5-5".into();
            let image_model = ModelInfo {
                supports_image_output: true,
                ..model("gpt-image-local")
            };
            state.models.retain(|m| m.id != image_model.id);
            state.models.push(image_model);
            let (provider_id, kind, model_id) = state.regenerate_target(&picture).expect("target");
            assert_eq!((provider_id, kind), (None, COMPATIBLE));
            assert_eq!(
                state.request_provider_id(provider_id, kind, &model_id),
                Err(ProviderChoiceError::Unclear(COMPATIBLE))
            );
        }
    }

    #[test]
    fn localhost_and_the_loopback_address_are_the_same_server() {
        let local = compatible_card("http://localhost:8000/v1/");
        let hosted = compatible_card(HOSTED_URL);
        let mut state = state_with(&[&hosted, &local]);
        scan(
            &mut state,
            vec![scanned(COMPATIBLE, LOCAL_URL, "vllm-model")],
        );
        pick(&mut state, "vllm-model");
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));

        assert!(!is_same_endpoint(
            "http://localhost:8000",
            "http://localhost:8001"
        ));
        assert!(!is_same_endpoint(
            "http://localhost.example.com",
            "http://127.0.0.1.example.com"
        ));
    }

    #[test]
    fn removed_card_is_not_replaced_by_the_only_one_left() {
        let vllm = compatible_card(LOCAL_URL);
        let proxy = compatible_card("http://127.0.0.1:4000/v1");
        let mut state = state_with(&[&vllm, &proxy]);
        list_models(&mut state, Some(vllm.id), "vllm-model");
        state.select_model_with_provider(Some(vllm.id), COMPATIBLE, "vllm-model");
        assert_eq!(state.active_request_provider_id(), Ok(Some(vllm.id)));
        state.providers.retain(|c| c.id != vllm.id);
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::Unavailable(COMPATIBLE))
        );
    }

    fn set_ollama_url(state: &mut ShaleUiState, base_url: &str) -> ProviderId {
        let mut providers = state.providers.clone();
        let ollama = providers
            .iter_mut()
            .find(|c| c.kind == ProviderKind::Ollama)
            .expect("Ollama card");
        ollama.base_url = base_url.into();
        let id = ollama.id;
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers,
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
        });
        id
    }

    #[test]
    fn local_ollama_models_are_not_offered_on_a_hosted_ollama_card() {
        let mut state = ShaleUiState::loaded();
        let hosted = set_ollama_url(&mut state, "https://ollama.example.com");
        scan(
            &mut state,
            vec![scanned(
                ProviderKind::Ollama,
                "http://127.0.0.1:11434",
                "local-model",
            )],
        );
        let quick_ask = state.quick_ask_model_options();
        assert!(
            quick_ask
                .iter()
                .all(|o| o.model_id != "local-model" || o.provider_id != Some(hosted))
        );
        let options = state.model_picker_options();
        for option in options.iter().filter(|o| o.provider_id == Some(hosted)) {
            assert_ne!(option.model_id, "local-model");
            assert!(option.status_label.starts_with("Hosted"));
        }
        let card = state.providers.iter().find(|c| c.id == hosted).unwrap();
        assert!(state.provider_status_badge(card).starts_with("Hosted"));

        pick(&mut state, "local-model");
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::NotSetUp(ProviderKind::Ollama))
        );

        // With the card on this computer, the same pick goes there.
        let local = set_ollama_url(&mut state, "http://localhost:11434");
        pick(&mut state, "local-model");
        assert_eq!(state.active_request_provider_id(), Ok(Some(local)));
    }

    #[test]
    fn local_private_never_uses_a_hosted_card() {
        let kind = ProviderKind::Ollama;
        let presets = shale_core::builtin_presets();
        let preset = presets
            .iter()
            .find(|p| p.id == LOCAL_PRIVATE_PRESET_ID)
            .expect("Local Private");
        let model_id = preset.default_model.clone().expect("model");

        let mut state = state_with(&[]);
        let ollama = set_ollama_url(&mut state, "https://ollama.example.com");
        // The hosted card lists the model of the preset, and Chat is already on it.
        let _ = state.apply_core_event(CoreEvent::ModelsUpdated {
            provider_id: Some(ollama),
            provider: kind,
            models: vec![ModelInfo {
                provider_kind: kind,
                ..model(&model_id)
            }],
        });
        state.select_model_with_provider(Some(ollama), kind, model_id.clone());
        assert_eq!(state.active_request_provider_id(), Ok(Some(ollama)));
        state.apply_preset(preset);
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        assert!(state.active_request_provider_id().is_err());
        assert!(state.quick_ask_request_provider_id().is_err());

        // Settings saved before cards had IDs, and a card whose address changed later.
        for saved in [None, Some(ollama)] {
            state.active_provider_id = saved;
            state.sync_quick_ask_model();
            let refused = Err(ProviderChoiceError::NotLocal(kind));
            assert_eq!(state.active_request_provider_id(), refused);
            assert_eq!(state.quick_ask_request_provider_id(), refused);
            // An Arena column asks with its own ID.
            assert_eq!(state.request_provider_id(saved, kind, &model_id), refused);
        }

        set_ollama_url(&mut state, "http://192.168.1.20:11434");
        state.apply_preset(preset);
        assert_eq!(state.active_request_provider_id(), Ok(Some(ollama)));
        assert_eq!(state.quick_ask_request_provider_id(), Ok(Some(ollama)));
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
            let window_id = state.window_id;
            let started = |ids: [Option<ProviderId>; 2]| CoreEvent::ArenaStarted {
                window_id,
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

        // A custom endpoint is never guessed from the ID of another kind, even if it lists the
        // model.
        list_models(&mut state, Some(hosted.id), "llama");
        state.active_provider_id = ollama;
        state.active_provider = COMPATIBLE;
        assert_eq!(
            state.active_request_provider_id(),
            Err(ProviderChoiceError::Unavailable(COMPATIBLE))
        );
    }

    /// A preset for a hosted endpoint names the same model as the scanned local server.
    #[test]
    fn model_picked_from_a_scanned_server_does_not_follow_the_preset() {
        let hosted = compatible_card(HOSTED_URL);
        let preset = shale_core::AssistantPreset {
            id: shale_core::PresetId::new(),
            default_provider: Some(COMPATIBLE),
            default_instance: Some(shale_core::PresetInstance::of(&hosted)),
            default_model: Some("shared".into()),
            ..shale_core::builtin_presets().remove(0)
        };
        let other_url = "http://127.0.0.1:8080/v1";
        // With two servers, no address is saved.
        for urls in [&[LOCAL_URL][..], &[LOCAL_URL, other_url][..]] {
            let mut state = state_with(&[&hosted]);
            let presets = CoreEvent::PresetsUpdated {
                presets: vec![preset.clone()],
                active_preset_id: Some(preset.id),
            };
            let _ = state.apply_core_event(presets.clone());
            state.apply_preset(&preset);
            assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));

            let servers = urls.iter().map(|url| scanned(COMPATIBLE, url, "shared"));
            scan(&mut state, servers.collect());
            state.select_model_with_provider(None, COMPATIBLE, "shared");
            assert_eq!(state.active_scanned_url.is_some(), urls.len() == 1);

            let preferences = state.to_preferences();
            let _ = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
            let mut restarted = restart(&state, vec![hosted.clone()]);
            let _ = restarted.apply_core_event(presets);
            for state in [&state, &restarted] {
                assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
                assert!(state.active_request_provider_id().is_err());
                assert!(state.quick_ask_request_provider_id().is_err());
                let message = state.undecided_provider_message(state.active_provider_id);
                assert!(message.is_some_and(|text| text.contains("then Add next to")));
            }

            // Once the server has a card, the saved address leads to it.
            let local = compatible_card(LOCAL_URL);
            set_providers(&mut restarted, vec![hosted.clone(), local.clone()]);
            if urls.len() == 1 {
                assert_eq!(restarted.active_request_provider_id(), Ok(Some(local.id)));
            } else {
                assert!(restarted.active_request_provider_id().is_err());
            }
        }
    }
}
