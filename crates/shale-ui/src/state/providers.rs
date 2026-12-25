//! Provider cards and local model servers: readiness, status, keys and model lists.

use shale_core::late_keychain_note;
use shale_core::local_runtime::{ModelHost, ServedContext};
use shale_core::{
    EndpointClass, InstalledLocalModel, ModelInfo, ProviderConfig, ProviderId, ProviderKind,
    server_address,
};

use super::ShaleUiState;
use super::models::format_model_count;
use super::types::{DeleteTarget, ModelSelection, PendingDelete};

/// Quick-add OpenAI-compatible provider preset shown in Settings -> Providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    pub tagline: &'static str,
}

/// Curated OpenAI-compatible provider presets matching `shale-providers::presets`.
pub const BUILTIN_PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "groq",
        name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        default_model: "openai/gpt-oss-120b",
        tagline: "Ultra-low latency LPU inference",
    },
    ProviderPreset {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com/v1",
        default_model: "deepseek-flash",
        tagline: "Reasoning & code generation",
    },
    ProviderPreset {
        id: "together",
        name: "Together AI",
        base_url: "https://api.together.xyz/v1",
        default_model: "moonshotai/Kimi-K3.1-Pro",
        tagline: "Open-weights serverless endpoints",
    },
    ProviderPreset {
        id: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai/v1",
        default_model: "mistral-large-latest",
        tagline: "European frontier models",
    },
    ProviderPreset {
        id: "perplexity",
        name: "Perplexity",
        base_url: "https://api.perplexity.ai",
        default_model: "sonar-pro",
        tagline: "Live search-grounded Sonar models",
    },
    ProviderPreset {
        id: "xai",
        name: "xAI Grok",
        base_url: "https://api.x.ai/v1",
        default_model: "grok-3",
        tagline: "Grok reasoning & real-time context",
    },
    ProviderPreset {
        id: "cerebras",
        name: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        default_model: "gpt-oss-120b",
        tagline: "Wafer-scale high-tok/s inference",
    },
    ProviderPreset {
        id: "fireworks",
        name: "Fireworks AI",
        base_url: "https://api.fireworks.ai/inference/v1",
        default_model: "accounts/fireworks/models/deepseek-r1",
        tagline: "Fast open-weights & function calling",
    },
];

impl ShaleUiState {
    /// Returns `true` while the chat may only be sent to this computer, or a local model is used
    /// under a preset made for local models. `/image` must not pick a hosted model then.
    #[must_use]
    pub fn stays_on_this_computer(&self) -> bool {
        self.model_params.local_only
            || (self.active_provider.is_local()
                && self
                    .active_preset()
                    .and_then(|preset| preset.default_provider)
                    .is_some_and(|kind| kind.is_local()))
    }

    /// Whether requests to this card stay on this computer or the local network.
    pub(super) fn is_local_card(
        &self,
        provider_id: Option<ProviderId>,
        kind: ProviderKind,
    ) -> bool {
        provider_id
            .and_then(|id| self.providers.iter().find(|card| card.id == id))
            .map_or(kind.is_local(), |card| {
                card.endpoint_class() == EndpointClass::Local
            })
    }

    /// Replaces what discovery once found on a local server with its newest model list, so
    /// that the model picker loses deleted models and the card counts new ones.
    pub(super) fn update_discovered_models(
        &mut self,
        provider_id: ProviderId,
        models: &[ModelInfo],
    ) {
        let Some(config) = self.providers.iter().find(|c| c.id == provider_id) else {
            return;
        };
        if !config.kind.is_local() {
            return;
        }
        for runtime in &mut self.discovered_runtimes {
            if runtime.kind == config.kind
                && server_address(&runtime.base_url) == server_address(&config.base_url)
            {
                runtime.models = models.to_vec();
            }
        }
    }

    /// Gives an open delete dialog the newest size and use of its model, or closes it if the
    /// model is no longer installed.
    pub(super) fn update_pending_model_delete(
        &mut self,
        provider_id: ProviderId,
        installed: &[InstalledLocalModel],
    ) {
        if let Some(PendingDelete {
            target:
                DeleteTarget::LocalModel {
                    provider_id: id,
                    model,
                    ..
                },
            ..
        }) = &mut self.pending_delete
            && *id == provider_id
        {
            match installed.iter().find(|entry| entry.name == model.name) {
                Some(newest) => *model = newest.clone(),
                None => self.pending_delete = None,
            }
        }
    }

    /// Closes an open delete dialog if its provider was removed or got another address, for
    /// example in another window. The question was about the old server.
    pub(super) fn close_outdated_model_delete(&mut self) {
        if let Some(PendingDelete {
            target:
                DeleteTarget::LocalModel {
                    provider_id,
                    base_url,
                    ..
                },
            ..
        }) = &self.pending_delete
            && !self.providers.iter().any(|config| {
                config.id == *provider_id && config.effective_base_url() == base_url.as_str()
            })
        {
            self.pending_delete = None;
        }
    }

    /// The Ollama card that the active model runs on, if Ollama is active.
    #[must_use]
    pub fn active_ollama_card(&self) -> Option<&ProviderConfig> {
        self.ollama_card_of(&self.window_model())
    }

    fn ollama_card_of(&self, model: &ModelSelection) -> Option<&ProviderConfig> {
        if model.provider != ProviderKind::Ollama {
            return None;
        }
        let id = self.request_card_id(model)?;
        self.providers.iter().find(|card| card.id == id)
    }

    /// Whether the active model runs on an Ollama server of the user, where its context
    /// size and residency can be chosen.
    #[must_use]
    pub fn active_model_host(&self) -> ModelHost {
        self.model_host_of(&self.window_model())
    }

    fn model_host_of(&self, model: &ModelSelection) -> ModelHost {
        let base_url = self
            .ollama_card_of(model)
            .map_or("", |card| card.base_url.as_str());
        ModelHost::of(model.provider, base_url, &model.model_id)
    }

    /// Context window of the model that the composer sends to, in tokens.
    ///
    /// For Ollama, the list of the card itself holds the best known size. A card without
    /// one shows the size that the user chose, because that is what the next request
    /// sends. The shared list may describe a model of the same name on another server.
    #[must_use]
    pub fn active_context_window(&self) -> usize {
        self.known_context_window_of(&self.composer_model())
            .unwrap_or(0)
    }

    pub(super) fn known_context_window_of(&self, model: &ModelSelection) -> Option<usize> {
        if model.provider != ProviderKind::Ollama {
            return self
                .model_info(model.provider, &model.model_id)
                .map(|m| m.context_window as usize)
                .filter(|&w| w > 0);
        }
        let listed_window = |models: &[ModelInfo]| {
            models
                .iter()
                .find(|m| m.provider_kind == ProviderKind::Ollama && m.id == model.model_id)
                .map(|m| m.context_window)
        };
        let card = self.ollama_card_of(model).map(|card| card.id);
        let settings = card
            .and_then(|id| self.ollama.get(&id))
            .copied()
            .unwrap_or_default();
        let host = self.model_host_of(model);
        let unlisted = ServedContext::default();
        let window = card
            .and_then(|id| listed_window(self.models_by_provider_id.get(&id)?))
            .or_else(|| unlisted.requested(host, settings))
            .or_else(|| listed_window(&self.models))
            .unwrap_or_else(|| unlisted.window(host, settings));
        (window > 0).then_some(window as usize)
    }

    /// Returns `true` when `cfg` is ready for requests (local or has an API key configured).
    ///
    /// Multiple `OpenAiCompatible` provider instances track key configuration independently
    /// by [`ProviderId`] via `configured_provider_ids`.
    #[must_use]
    pub fn is_provider_configured(&self, cfg: &ProviderConfig) -> bool {
        if cfg.kind.is_local() {
            return true;
        }
        if self.configured_provider_ids.contains(&cfg.id) {
            return true;
        }
        // `configured_keys` is per kind, so it says nothing about a provider with a key of its own.
        Self::uses_default_key_slot(cfg) && self.configured_keys.contains(&cfg.kind)
    }

    /// Whether the key of `cfg` is the one that stands for its whole [`ProviderKind`].
    pub(crate) fn uses_default_key_slot(cfg: &ProviderConfig) -> bool {
        cfg.kind != ProviderKind::OpenAiCompatible
            && cfg.keychain_account == cfg.kind.default_keychain_account()
    }

    /// Returns `true` when an `OpenAiCompatible` provider has a non-empty endpoint `base_url`
    /// and can therefore be called without an API key (matching `shale-providers` where
    /// `needs_key = false` for `OpenAiCompatible`, e.g., mock-server, vLLM, llama-server, LocalAI).
    #[must_use]
    fn is_openai_compatible_endpoint_ready(cfg: &ProviderConfig) -> bool {
        cfg.kind == ProviderKind::OpenAiCompatible && !cfg.base_url.trim().is_empty()
    }

    /// Returns `true` when `(provider_id, provider)` is configured and reachable for requests.
    ///
    /// Local providers require an online runtime probe; `OpenAiCompatible` endpoints are ready
    /// with either a stored API key or a configured non-empty `base_url`; cloud providers
    /// require a configured API key.
    #[must_use]
    pub fn is_provider_ready(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> bool {
        let provider_id = provider_id.filter(|id| *id != ProviderId::UNRESOLVED);
        let card = provider_id.and_then(|id| self.providers.iter().find(|c| c.id == id));
        if provider.is_local() {
            return card.map_or_else(
                || self.is_local_provider_online(provider),
                |card| self.is_local_card_online(card),
            );
        }
        if let Some(pid) = provider_id {
            if let Some(cfg) = card {
                return self.is_provider_configured(cfg)
                    || Self::is_openai_compatible_endpoint_ready(cfg);
            }
            return self.configured_provider_ids.contains(&pid)
                || (provider != ProviderKind::OpenAiCompatible
                    && self.configured_keys.contains(&provider));
        }
        if provider == ProviderKind::OpenAiCompatible {
            return self.providers.iter().any(|c| {
                c.kind == provider
                    && (self.is_provider_configured(c)
                        || Self::is_openai_compatible_endpoint_ready(c))
            }) || self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible);
        }
        self.configured_keys.contains(&provider)
            || self
                .providers
                .iter()
                .any(|c| c.kind == provider && self.is_provider_configured(c))
    }

    /// Returns a human-readable readiness status label for a provider in the model picker.
    #[must_use]
    pub fn provider_readiness_label(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
    ) -> &'static str {
        let is_ready = self.is_provider_ready(provider_id, provider);
        let provider_id = provider_id.filter(|id| *id != ProviderId::UNRESOLVED);
        if provider.is_local() {
            let is_hosted = self
                .providers
                .iter()
                .any(|c| Some(c.id) == provider_id && c.endpoint_class() == EndpointClass::Hosted);
            if is_hosted {
                if is_ready {
                    "Hosted · Models loaded"
                } else {
                    "Hosted · Not checked"
                }
            } else if is_ready {
                "Local · Online"
            } else {
                "Local · Offline"
            }
        } else if provider == ProviderKind::OpenAiCompatible
            && provider_id.is_none()
            && self
                .discovered_runtimes
                .iter()
                .any(|r| r.online && r.kind == ProviderKind::OpenAiCompatible)
        {
            "Local · Online"
        } else if is_ready {
            "Configured"
        } else {
            "No key"
        }
    }

    /// Returns the number of catalog models associated with a specific provider instance.
    #[must_use]
    pub fn provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
            return list.len();
        }
        self.models
            .iter()
            .filter(|m| m.provider_kind == cfg.kind)
            .count()
    }

    /// Returns `true` when a local inference runtime of `kind` was confirmed online by a real probe.
    #[must_use]
    pub fn is_local_provider_online(&self, kind: ProviderKind) -> bool {
        if !kind.is_local() {
            return false;
        }
        if self
            .discovered_runtimes
            .iter()
            .any(|r| r.online && r.kind == kind)
        {
            return true;
        }
        kind == ProviderKind::Ollama && self.local_ollama_detected
    }

    /// Returns whether a card of a local runtime is reachable.
    ///
    /// A scan only looks at this computer. A card with another address counts as reachable once
    /// its own models were loaded.
    #[must_use]
    pub fn is_local_card_online(&self, card: &ProviderConfig) -> bool {
        if self.online_runtime_of_card(card).is_some() {
            return true;
        }
        let url = card.effective_base_url();
        if !url.contains("//localhost") && !url.contains("//127.0.0.1") {
            return self
                .models_by_provider_id
                .get(&card.id)
                .is_some_and(|list| !list.is_empty());
        }
        // Without a scan result, only the flag says that Ollama runs at its usual address.
        self.discovered_runtimes.is_empty() && self.is_local_provider_online(card.kind)
    }

    /// Returns the number of live-probed models for a local provider, or `0` when offline
    /// (never counting static fallback catalog entries as detected local models).
    #[must_use]
    pub fn local_provider_model_count(&self, cfg: &ProviderConfig) -> usize {
        if !self.is_local_card_online(cfg) {
            return 0;
        }
        if let Some(rt) = self.online_runtime_of_card(cfg) {
            return rt.models.len();
        }
        self.provider_model_count(cfg)
    }

    /// Returns `true` if a key saved for `cfg` is lost on exit, because the whole
    /// secret store is volatile or because this key could not be written to it.
    #[must_use]
    pub fn is_provider_key_session_only(&self, cfg: &ProviderConfig) -> bool {
        self.secret_store_volatile || self.session_only_provider_ids.contains(&cfg.id)
    }

    /// Formats the status badge text shown on a provider card in Settings → Providers.
    #[must_use]
    pub fn provider_status_badge(&self, cfg: &ProviderConfig) -> String {
        if cfg.kind.is_local() && cfg.endpoint_class() == EndpointClass::Hosted {
            let count = self.models_by_provider_id.get(&cfg.id).map_or(0, Vec::len);
            format!("Hosted · {}", format_model_count(count))
        } else if cfg.kind.is_local() {
            if self.is_local_card_online(cfg) {
                let live_count = self.local_provider_model_count(cfg);
                format!("Local · {}", format_model_count(live_count))
            } else {
                "Local · Not detected".to_owned()
            }
        } else if self.is_provider_configured(cfg) {
            let storage_label = if self.is_provider_key_session_only(cfg) {
                "Session only"
            } else {
                "Keychain"
            };
            format!(
                "{storage_label} · {}",
                format_model_count(self.provider_model_count(cfg))
            )
        } else {
            "Not configured".to_owned()
        }
    }

    /// Subtitle displayed under the `Settings → Providers` page heading.
    #[must_use]
    pub fn providers_settings_subtitle(&self) -> &'static str {
        if self.secret_store_volatile {
            concat!(
                "OS keychain is unavailable — API keys you enter now are held in volatile memory for this session only (cleared on restart) and are never stored in the database. A key saved in the keychain earlier cannot be read right now, so its provider may show \"Not configured\". ",
                late_keychain_note!()
            )
        } else if self
            .providers
            .iter()
            .any(|cfg| self.is_provider_key_session_only(cfg))
        {
            "API keys are never stored in the database. Keys marked \"Session only\" are held in memory and lost on restart."
        } else {
            "API keys live exclusively in your OS keychain and are never stored in the database."
        }
    }

    /// Compact storage badge shown beside the API key label on each cloud provider card.
    #[must_use]
    pub fn provider_key_storage_label(&self, cfg: &ProviderConfig) -> &'static str {
        if self.is_provider_key_session_only(cfg) {
            "Session only"
        } else {
            "Stored in OS Keychain"
        }
    }

    /// Placeholder text shown in empty provider API key inputs.
    #[must_use]
    pub fn provider_api_key_placeholder(&self) -> &'static str {
        if self.secret_store_volatile {
            "Enter API key (session only — cleared on restart)"
        } else {
            "Enter API key (stored in OS keychain)"
        }
    }
}
