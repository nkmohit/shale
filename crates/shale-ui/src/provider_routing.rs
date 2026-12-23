//! Decides which provider instance a preset or a restored selection sends to.
//!
//! The engine sends to the instance named by `active_provider_id`. Presets name a
//! provider kind, and several instances can share one, some on this machine and some
//! hosted. Nothing here guesses between them: without a clear match the selection gets
//! [`ProviderId::UNRESOLVED`], which is refused everywhere until the user decides.

use std::net::IpAddr;

use shale_core::{AssistantPreset, PresetInstance, ProviderConfig, ProviderId, ProviderKind};
use url::{Host, Url};

use crate::state::ShaleUiState;

/// Returns the address requests to `config` go to.
fn endpoint(config: &ProviderConfig) -> &str {
    let configured = config.base_url.trim().trim_end_matches('/');
    if configured.is_empty() {
        config.kind.default_base_url().trim_end_matches('/')
    } else {
        configured
    }
}

/// Returns whether `config` points at this machine or at the local network, using the
/// same host rules as the provider clients. Anything unclear counts as hosted.
fn is_on_local_network(config: &ProviderConfig) -> bool {
    let Ok(url) = Url::parse(endpoint(config)) else {
        return false;
    };
    let ip = match url.host() {
        Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) => IpAddr::V6(ip).to_canonical(),
        Some(Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            return !name.contains('.')
                || [".localhost", ".local", ".lan"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix));
        }
        None => return false,
    };
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
    }
}

impl ShaleUiState {
    /// Returns the instance `preset` sends to, where `kind` is its default provider.
    ///
    /// A preset that recorded its instance uses only that one, at the same address.
    pub(crate) fn instance_for_preset(
        &self,
        preset: &AssistantPreset,
        kind: ProviderKind,
    ) -> ProviderId {
        let Some(recorded) = &preset.default_instance else {
            return self.instance_for_kind(kind);
        };
        self.providers
            .iter()
            .find(|c| c.kind == kind && recorded.matches(c))
            .map_or(ProviderId::UNRESOLVED, |c| c.id)
    }

    /// Returns the instance to use when only the provider kind is known.
    ///
    /// The active instance is kept if it fits. Otherwise the choice must be clear: the
    /// one instance at the provider's standard address, or the only instance. Local
    /// kinds never resolve to a hosted address. Custom endpoints have nothing in common
    /// but the protocol, so for them the kind alone never decides.
    pub(crate) fn instance_for_kind(&self, kind: ProviderKind) -> ProviderId {
        if kind == ProviderKind::OpenAiCompatible {
            return ProviderId::UNRESOLVED;
        }
        let candidates: Vec<&ProviderConfig> = self
            .providers
            .iter()
            .filter(|c| c.kind == kind && (!kind.is_local() || is_on_local_network(c)))
            .collect();
        if let Some(active) = candidates
            .iter()
            .find(|c| Some(c.id) == self.active_provider_id)
        {
            return active.id;
        }
        let standard: Vec<&&ProviderConfig> = candidates
            .iter()
            .filter(|c| endpoint(c) == kind.default_base_url().trim_end_matches('/'))
            .collect();
        match (standard.as_slice(), candidates.as_slice()) {
            ([only], _) => only.id,
            (_, [only]) => only.id,
            _ => ProviderId::UNRESOLVED,
        }
    }

    /// Returns the active instance in the form a new preset records it.
    pub(crate) fn active_instance(&self) -> Option<PresetInstance> {
        self.providers
            .iter()
            .find(|c| Some(c.id) == self.active_provider_id && c.kind == self.active_provider)
            .map(PresetInstance::of)
    }

    /// Corrects a selection that would send somewhere else than the user is shown.
    ///
    /// Runs whenever preferences, providers or presets arrive, in any order. It covers
    /// selections saved by versions that kept the previous instance after a preset
    /// switch, and instances whose address changed since the preset was applied. It
    /// also completes an undecided selection once a fitting provider exists.
    pub(crate) fn repair_active_provider_id(&mut self) {
        if !self.providers_loaded {
            return;
        }
        let kind = self.active_provider;
        // The active preset, as long as the user has not picked another model since.
        let preset = self.active_preset().filter(|p| {
            p.default_provider == Some(kind)
                && p.default_model
                    .as_ref()
                    .is_none_or(|model| *model == self.active_model_id)
        });
        let is_usable = match self.active_provider_id {
            None => !(kind.is_local() && self.providers.iter().any(|c| c.kind == kind)),
            Some(ProviderId::UNRESOLVED) => false,
            Some(id) => match self.providers.iter().find(|c| c.id == id) {
                // Removed: the engine refuses the request.
                None => true,
                Some(config) if config.kind != kind => false,
                Some(config) => preset.is_none_or(|p| match &p.default_instance {
                    Some(recorded) => recorded.provider_id != config.id || recorded.matches(config),
                    None => !kind.is_local() || is_on_local_network(config),
                }),
            },
        };
        if !is_usable {
            self.active_provider_id = Some(preset.map_or_else(
                || self.instance_for_kind(kind),
                |preset| self.instance_for_preset(preset, kind),
            ));
        }
    }

    /// Explains what to set up when `provider_id` is undecided, or returns `None` when
    /// it is not. Nothing may be sent with an undecided provider.
    pub(crate) fn undecided_provider_message(
        &self,
        provider_id: Option<ProviderId>,
    ) -> Option<String> {
        if provider_id != Some(ProviderId::UNRESOLVED) {
            return None;
        }
        let kind = self.active_provider;
        let name = kind.display_name();
        Some(if kind.is_local() {
            format!(
                "Nothing was sent. No single {name} provider on this computer or your local \
                 network matches. Set one up in Settings → Providers, or choose another model."
            )
        } else {
            format!(
                "Nothing was sent. The preset does not match one {name} provider at the same \
                 address. Select the provider in Settings → Presets, or choose a model."
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_core::{AppPreferences, CoreEvent, builtin_presets};

    const LOCAL_URL: &str = "http://127.0.0.1:8000/v1";
    const HOSTED_URL: &str = "https://llm.example.com/v1";

    fn provider(kind: ProviderKind, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base_url.into(),
            ..ProviderConfig::for_kind(kind)
        }
    }

    fn state_with(providers: &[&ProviderConfig]) -> ShaleUiState {
        let mut state = ShaleUiState::default();
        load_providers(&mut state, providers);
        state
    }

    fn load_providers(state: &mut ShaleUiState, providers: &[&ProviderConfig]) {
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: providers.iter().map(|c| (*c).clone()).collect(),
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
        });
    }

    fn select(state: &mut ShaleUiState, config: &ProviderConfig, model: &str) {
        state.select_model_with_provider(Some(config.id), config.kind, model);
    }

    fn local_private() -> AssistantPreset {
        builtin_presets()
            .into_iter()
            .find(|p| p.default_provider == Some(ProviderKind::Ollama))
            .expect("built-in local preset")
    }

    /// The preset a user saves while chatting with `config`.
    fn preset_saved_on(config: &ProviderConfig) -> AssistantPreset {
        AssistantPreset {
            default_provider: Some(config.kind),
            default_instance: Some(PresetInstance::of(config)),
            default_model: Some("qwen".into()),
            ..local_private()
        }
    }

    #[test]
    fn local_private_leaves_a_hosted_provider() {
        let hosted = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        let mut state = state_with(&[&hosted, &ollama]);
        select(&mut state, &hosted, "claude-sonnet-5-5");
        state.apply_preset(&local_private());
        assert_eq!(state.active_provider, ProviderKind::Ollama);
        assert_eq!(state.active_provider_id, Some(ollama.id));
        assert_eq!(state.to_preferences().active_provider_id, Some(ollama.id));
    }

    #[test]
    fn local_private_never_uses_a_hosted_ollama_address() {
        let hosted = provider(ProviderKind::Ollama, "https://ollama.example.com");
        let local = provider(ProviderKind::Ollama, "http://192.168.1.20:11434");
        for providers in [[&hosted, &local], [&local, &hosted]] {
            let mut state = state_with(&providers);
            select(&mut state, &hosted, "custom");
            state.apply_preset(&local_private());
            assert_eq!(state.active_provider_id, Some(local.id));
        }

        let mut state = state_with(&[&hosted]);
        select(&mut state, &hosted, "custom");
        state.apply_preset(&local_private());
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        assert!(
            state
                .undecided_provider_message(state.active_provider_id)
                .is_some_and(|message| message.contains("Settings → Providers"))
        );
        // Quick Ask follows the chat selection instead of falling back to a hosted model.
        assert_eq!(state.quick_ask.provider_id, Some(ProviderId::UNRESOLVED));

        // Setting up a local provider completes the selection.
        load_providers(&mut state, &[&hosted, &local]);
        assert_eq!(state.active_provider_id, Some(local.id));
    }

    #[test]
    fn preset_for_a_local_custom_endpoint_ignores_a_hosted_one_in_either_order() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let local = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        for custom in [[&hosted, &local], [&local, &hosted]] {
            for current in [&hosted, &ollama] {
                let mut state = state_with(&[custom[0], custom[1], &ollama]);
                select(&mut state, current, "other");
                state.apply_preset(&preset_saved_on(&local));
                assert_eq!(state.active_provider_id, Some(local.id));
            }
        }
    }

    #[test]
    fn preset_is_not_sent_when_its_endpoint_is_gone_moved_or_unknown() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let local = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let moved = ProviderConfig {
            base_url: HOSTED_URL.into(),
            ..local.clone()
        };
        let preset = preset_saved_on(&local);
        // Saved before presets recorded their instance.
        let old_preset = AssistantPreset {
            default_instance: None,
            ..preset.clone()
        };
        let cases: [(&[&ProviderConfig], &AssistantPreset); 4] = [
            (&[&hosted], &preset),
            (&[&hosted, &moved], &preset),
            (&[&hosted, &local], &old_preset),
            (&[&local, &hosted], &old_preset),
        ];
        for (providers, preset) in cases {
            let mut state = state_with(providers);
            select(&mut state, &hosted, "other");
            state.apply_preset(preset);
            assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
            assert!(
                state
                    .undecided_provider_message(state.active_provider_id)
                    .is_some()
            );
        }
    }

    #[test]
    fn restart_never_restores_a_local_preset_onto_a_hosted_endpoint() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let local = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        let restart = |saved_id, preset: &AssistantPreset, providers: &[&ProviderConfig]| {
            let preferences = CoreEvent::PreferencesLoaded {
                preferences: AppPreferences {
                    active_provider: preset.default_provider.expect("provider"),
                    active_provider_id: saved_id,
                    active_model_id: preset.default_model.clone().expect("model"),
                    ..AppPreferences::default()
                },
            };
            let presets = CoreEvent::PresetsUpdated {
                presets: vec![preset.clone()],
                active_preset_id: Some(preset.id),
            };
            let providers = CoreEvent::ProvidersUpdated {
                providers: providers.iter().map(|c| (*c).clone()).collect(),
                configured_keys: Vec::new(),
                configured_provider_ids: Vec::new(),
            };
            // The engine loads these independently, so they can arrive in any order.
            let orders = [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ];
            let restored: Vec<_> = orders
                .iter()
                .map(|order| {
                    let events = [&preferences, &presets, &providers];
                    let mut state = ShaleUiState::default();
                    for &index in order {
                        let _ = state.apply_core_event(events[index].clone());
                    }
                    state.active_provider_id
                })
                .collect();
            assert!(restored.iter().all(|id| *id == restored[0]), "{restored:?}");
            restored[0]
        };

        for custom in [[&hosted, &local], [&local, &hosted]] {
            let providers = [custom[0], custom[1], &ollama];
            // What earlier versions saved after a switch from the hosted endpoint.
            assert_eq!(
                restart(Some(hosted.id), &local_private(), &providers),
                Some(ollama.id)
            );
            // Applied, saved and restored by this version.
            let preset = preset_saved_on(&local);
            assert_eq!(restart(Some(local.id), &preset, &providers), Some(local.id));
            // Refused before the restart, and still refused after it.
            let old_preset = AssistantPreset {
                default_instance: None,
                ..preset
            };
            assert_eq!(
                restart(Some(ProviderId::UNRESOLVED), &old_preset, &providers),
                Some(ProviderId::UNRESOLVED)
            );
        }
        // The provider was pointed at a hosted address before the restart.
        let moved = ProviderConfig {
            base_url: HOSTED_URL.into(),
            ..local.clone()
        };
        assert_eq!(
            restart(Some(local.id), &preset_saved_on(&local), &[&moved]),
            Some(ProviderId::UNRESOLVED)
        );
    }

    #[test]
    fn choosing_a_model_by_hand_ends_an_undecided_selection() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let mut state = state_with(&[&hosted]);
        state.apply_preset(&local_private());
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        select(&mut state, &hosted, "other");
        load_providers(&mut state, &[&hosted]);
        assert_eq!(state.active_provider_id, Some(hosted.id));
    }

    #[test]
    fn cycling_models_moves_to_an_instance_of_the_next_provider() {
        let hosted = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        let mut state = state_with(&[&hosted, &ollama]);
        state.models.retain(|m| {
            matches!(
                m.provider_kind,
                ProviderKind::Anthropic | ProviderKind::Ollama
            )
        });
        select(&mut state, &hosted, "claude-sonnet-5-5");
        for _ in 0..state.models.len() {
            state.cycle_model();
            let expected = if state.active_provider == ProviderKind::Ollama {
                ollama.id
            } else {
                hosted.id
            };
            assert_eq!(state.active_provider_id, Some(expected));
        }
    }

    #[test]
    fn local_addresses_are_told_apart_from_hosted_ones() {
        for (url, expected) in [
            ("", true),
            ("http://localhost:11434", true),
            ("http://[::1]:11434", true),
            ("http://10.0.0.5:11434", true),
            ("http://gpu-box:11434", true),
            ("http://gpu.lan:11434", true),
            ("https://ollama.com", false),
            ("https://localhost.example.com", false),
            ("https://localhost@example.com", false),
            ("https://8.8.8.8", false),
            ("not a url", false),
        ] {
            let config = provider(ProviderKind::Ollama, url);
            assert_eq!(is_on_local_network(&config), expected, "{url}");
        }
    }
}
