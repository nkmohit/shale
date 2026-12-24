//! Provider fields of the settings: address, key, prices and model parameters, and the choice of
//! a provider for a request.

use std::collections::HashSet;

use gpui_kit::{Context, Focusable, Window};
use shale_core::{
    AppCommand, NotificationLevel, ProviderChoiceError, ProviderConfig, ProviderId, ProviderKind,
    ProviderPrice,
};

use crate::provider_routing::NOTHING_SENT;
use crate::state::{ModelSelection, ProviderPreset};

use super::root_inputs::parse_max_tokens;
use super::{ShaleRootView, TOP_P_SLIDER_WHEN_OFF};

impl ShaleRootView {
    /// Tells the user what to set up when no provider could be chosen for the selected
    /// model. Returns `true` in that case, and the caller must not send anything.
    pub(crate) fn refuse_undecided_provider(&mut self, cx: &mut Context<Self>) -> bool {
        let provider_id = self.state.active_provider_id;
        let Some(message) = self.state.undecided_provider_message(provider_id) else {
            return false;
        };
        self.ask_for_provider(message, cx);
        true
    }

    /// Synchronizes `temp_slider`, `top_p_slider`, and any materialized Inspector inputs with `state.model_params`.
    pub(crate) fn sync_model_param_widgets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let temp = self.state.model_params.temperature.unwrap_or(0.7);
        let top_p = self
            .state
            .model_params
            .top_p
            .unwrap_or(TOP_P_SLIDER_WHEN_OFF);

        self.temp_slider
            .update(cx, |slider, cx| slider.set_value(temp, window, cx));
        self.top_p_slider
            .update(cx, |slider, cx| slider.set_value(top_p, window, cx));
        if let Some(max_tokens_input) = &self.max_tokens_input {
            let max_tokens_input = max_tokens_input.clone();
            let shown_max_tokens = parse_max_tokens(&max_tokens_input.read(cx).value());
            // Unfinished text such as "0" is judged when the edit ends, not by a save elsewhere.
            let max_tokens_unfinished = shown_max_tokens.is_none()
                && max_tokens_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window);
            if shown_max_tokens != Some(self.state.model_params.max_tokens)
                && !max_tokens_unfinished
            {
                // The value came from elsewhere and replaces the text, which ends the edit.
                self.max_tokens_before_edit = None;
                let max_tokens = self.max_tokens_text();
                max_tokens_input.update(cx, |input, cx| input.set_value(max_tokens, window, cx));
            }
        }
        if let Some(sys_input) = &self.inspector_system_prompt_input {
            // Someone who has just emptied the editor to write a new prompt must not get the
            // preset's text back under the cursor.
            if self.state.model_params.system_prompt.is_none()
                && sys_input.read(cx).value().trim().is_empty()
                && sys_input.read(cx).focus_handle(cx).is_focused(window)
            {
                return;
            }
            let sys_prompt = self.state.editable_system_prompt();
            if sys_input.read(cx).value() != sys_prompt {
                sys_input.update(cx, |input, cx| input.set_value(sys_prompt, window, cx));
            }
        }
    }

    /// Synchronizes `provider_key_inputs` and `provider_url_inputs` by [`ProviderId`] so multiple
    /// `OpenAiCompatible` provider instances coexist cleanly without clobbering each other.
    ///
    /// This replaces typed base URLs with the saved ones, so call it only after the provider list
    /// changes. It never creates inputs: the engine sends the provider list to every window at
    /// startup, long before anyone opens Settings. Rendering the Providers tab creates the missing
    /// ones from the current list through [`Self::ensure_provider_inputs`].
    pub(crate) fn sync_provider_url_widgets(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_ids: HashSet<ProviderId> = self.state.providers.iter().map(|c| c.id).collect();
        self.provider_key_inputs
            .retain(|id, _| active_ids.contains(id));
        self.provider_url_inputs
            .retain(|id, _| active_ids.contains(id));
        self.provider_price_inputs
            .retain(|id, _| active_ids.contains(id));

        let key_placeholder = self.state.provider_api_key_placeholder();
        for cfg in &self.state.providers {
            if let Some(key_input) = self.provider_key_inputs.get(&cfg.id) {
                key_input.update(cx, |input, cx| {
                    input.set_placeholder(key_placeholder, window, cx);
                });
            }

            if let Some(url_input) = self.provider_url_inputs.get(&cfg.id)
                && url_input.read(cx).value().as_ref() != cfg.base_url.as_str()
            {
                let target_url = cfg.base_url.clone();
                url_input.update(cx, |input, cx| input.set_value(target_url, window, cx));
            }
        }
    }

    /// Shows the saved price of every card.
    pub(crate) fn sync_provider_price_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for cfg in &self.state.providers {
            let Some(inputs) = self.provider_price_inputs.get(&cfg.id) else {
                continue;
            };
            for (input, text) in inputs.iter().zip(self.state.provider_price_texts(cfg)) {
                if input.read(cx).value().as_ref() != text.as_str() {
                    input.update(cx, |input, cx| input.set_value(text, window, cx));
                }
            }
        }
    }

    /// Saves the price typed into the card, which now points to `base_url`.
    ///
    /// A price belongs to one server. If the user changes the address but not the price, the
    /// price is removed and has to be entered again.
    pub(crate) fn save_provider_price(
        &mut self,
        card: &ProviderConfig,
        base_url: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(inputs) = self.provider_price_inputs.get(&card.id) else {
            return;
        };
        let texts = [0, 1].map(|i| inputs[i].read(cx).value().trim().to_owned());
        let updated = ProviderConfig {
            base_url: base_url.to_owned(),
            ..card.clone()
        };
        let saved_texts = self.state.provider_price_texts(card);
        let is_other_server = !self
            .state
            .provider_prices
            .iter()
            .any(|p| p.applies_to(card) && p.applies_to(&updated));
        if texts == saved_texts && !is_other_server {
            return;
        }
        let rates = if texts == saved_texts || texts.iter().all(String::is_empty) {
            None
        } else {
            let price = match (texts[0].parse(), texts[1].parse()) {
                (Ok(input), Ok(output)) => Some(ProviderPrice {
                    provider_id: card.id,
                    base_url: base_url.to_owned(),
                    rates: shale_core::ModelPricing::new(input, output),
                }),
                _ => None,
            };
            let Some(price) = price.filter(ProviderPrice::is_valid) else {
                self.state.push_notification(
                    NotificationLevel::Warning,
                    "Price Not Saved",
                    "Enter both prices in USD per million tokens, for example 0 and 0 for a server that costs nothing. The highest price is 100000.",
                );
                self.ensure_toast_timer(cx);
                return;
            };
            Some(price.rates)
        };
        if rates.is_none()
            && !self
                .state
                .provider_prices
                .iter()
                .any(|p| p.provider_id == card.id)
        {
            return;
        }
        self.emit_command(AppCommand::SetProviderPrice {
            provider_id: card.id,
            base_url: base_url.to_owned(),
            rates,
        });
    }

    /// Synchronizes credential input placeholders across Providers and MCP forms whenever the
    /// active secret store switches between persistent OS keychain and volatile session memory.
    pub(crate) fn sync_secret_store_placeholders(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_placeholder = self.state.provider_api_key_placeholder();
        for key_input in self.provider_key_inputs.values() {
            key_input.update(cx, |input, cx| {
                input.set_placeholder(key_placeholder, window, cx);
            });
        }
        self.sync_mcp_secret_value_placeholders(window, cx);
    }

    /// Installs a curated provider preset by emitting [`AppCommand::InstallProviderPreset`]
    /// and ensuring an independent [`ProviderId`]-keyed provider card exists immediately.
    pub(crate) fn apply_provider_preset(
        &mut self,
        preset: ProviderPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let account = format!("provider:{}", preset.id);
        let already_installed = self
            .state
            .providers
            .iter()
            .any(|c| c.base_url == preset.base_url || c.keychain_account == account);
        if !already_installed {
            self.state.providers.insert(
                0,
                ProviderConfig {
                    id: ProviderId::new(),
                    kind: ProviderKind::OpenAiCompatible,
                    display_name: preset.name.into(),
                    base_url: preset.base_url.into(),
                    enabled: true,
                    keychain_account: account,
                },
            );
            self.sync_provider_url_widgets(window, cx);
        }
        self.emit_command(AppCommand::InstallProviderPreset {
            preset_id: preset.id.into(),
        });
        self.state.push_notification(
            NotificationLevel::Success,
            format!("{} preset installed", preset.name),
            format!("Endpoint ready at {}", preset.base_url),
        );
        cx.notify();
    }

    /// Triggers concurrent loopback probing for Ollama, LM Studio, vLLM, llama.cpp, and peers.
    pub(crate) fn trigger_local_runtime_discovery(&mut self, cx: &mut Context<Self>) {
        self.state.local_discovery_in_progress = true;
        self.emit_command(AppCommand::DiscoverLocalRuntimes);
        cx.notify();
    }

    /// Returns the card for a request with the model selected in Chat, see
    /// [`Self::request_provider_for`].
    pub(crate) fn chat_request_provider(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        self.request_provider_for(&self.state.window_model(), cx)
    }

    /// Returns the card for a request with `model`.
    ///
    /// If the card is unclear, asks the user to choose. The caller must then send nothing and
    /// keep what the user typed.
    pub(crate) fn request_provider_for(
        &mut self,
        model: &ModelSelection,
        cx: &mut Context<Self>,
    ) -> Result<Option<ProviderId>, ProviderChoiceError> {
        if *model == self.state.window_model() {
            // First, because this text names the preset that led here.
            if self.refuse_undecided_provider(cx) {
                return Err(ProviderChoiceError::NotSetUp(model.provider));
            }
        } else if let Some(message) = self.state.loading_message(NOTHING_SENT) {
            self.ask_for_provider(message, cx);
            return Err(ProviderChoiceError::StillLoading);
        }
        let choice = if *model == self.state.window_model() {
            self.state.active_request_provider_id()
        } else {
            self.state.card_for_request(
                model.provider_id,
                model.provider,
                &model.model_id,
                self.state.model_params.local_only,
            )
        };
        if let Err(err) = choice {
            self.ask_for_provider(format!("{}: {err}", model.model_id), cx);
        }
        choice
    }

    pub(super) fn ask_for_provider(&mut self, message: String, cx: &mut Context<Self>) {
        self.state
            .push_notification(NotificationLevel::Warning, "Choose a Provider", message);
        cx.notify();
    }
}
