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

    /// Returns whether a provider of `kind` may have been chosen to keep prompts private.
    /// Nothing else may stand in for such a provider.
    pub(crate) fn may_be_private(kind: ProviderKind) -> bool {
        kind.is_local() || kind == ProviderKind::OpenAiCompatible
    }

    /// Stores the provider that the user or a preset just chose.
    pub(crate) fn set_chosen_provider_id(&mut self, provider_id: Option<ProviderId>) {
        self.active_provider_id = provider_id;
        self.active_provider_id_is_exact = true;
        self.active_provider_id_was_repaired = false;
    }

    /// Drops what was derived from the active preset before another one, applied in a
    /// different window, takes its place.
    pub(crate) fn forget_choices_of_previous_preset(&mut self) {
        self.quick_ask.custom_model_selected = false;
        if self.active_provider_id_was_repaired {
            self.active_provider_id = Some(ProviderId::UNRESOLVED);
        }
    }

    /// Returns the preset the current selection comes from: the active one, as long as
    /// the user has not picked another model since.
    fn preset_of_selection(&self) -> Option<&AssistantPreset> {
        self.active_preset().filter(|p| self.is_selected_by(p))
    }

    /// Returns a preset for the current custom endpoint and model that was saved before
    /// presets recorded their provider. Such a preset left the previous ID in place, so
    /// it also casts doubt on the selection when another preset is active by now.
    fn unrecorded_custom_preset(&self) -> Option<&AssistantPreset> {
        if self.active_provider != ProviderKind::OpenAiCompatible {
            return None;
        }
        self.presets
            .iter()
            .find(|p| p.default_instance.is_none() && self.is_selected_by(p))
    }

    fn is_selected_by(&self, preset: &AssistantPreset) -> bool {
        preset.default_provider == Some(self.active_provider)
            && preset
                .default_model
                .as_ref()
                .is_none_or(|model| *model == self.active_model_id)
    }

    /// Corrects a selection that would send somewhere else than the user is shown.
    ///
    /// Runs whenever preferences, providers or presets arrive, in any order, and decides
    /// once providers and presets are both known. It covers selections saved by versions
    /// that kept the previous instance after a preset switch, instances that were removed,
    /// and instances whose address changed since the preset was applied. It also completes
    /// an undecided selection once a fitting provider exists.
    ///
    /// Returns `true` when the preferences must be saved so that a restart does not trust
    /// the ID of an earlier version again.
    #[must_use]
    pub(crate) fn repair_active_provider_id(&mut self) -> bool {
        if !self.providers_loaded || !self.presets_loaded {
            return false;
        }
        let kind = self.active_provider;
        let preset = self.preset_of_selection();
        let is_from_older_version = !self.active_provider_id_is_exact;
        let is_usable = match self.active_provider_id {
            None => !Self::may_be_private(kind),
            Some(id) => match self.providers.iter().find(|c| c.id == id) {
                // Undecided, removed, or of another kind than the user is shown.
                None => false,
                Some(config) if config.kind != kind => false,
                Some(config) => match preset.map(|p| &p.default_instance) {
                    Some(Some(recorded)) if recorded.provider_id == id => recorded.matches(config),
                    // Picked by hand after the preset, which earlier versions did not tell
                    // apart from an ID that was left over.
                    Some(Some(_)) => !is_from_older_version,
                    Some(None) if kind.is_local() => is_on_local_network(config),
                    _ => !is_from_older_version || self.unrecorded_custom_preset().is_none(),
                },
            },
        };
        let repaired = (!is_usable).then(|| {
            preset.map_or_else(
                || self.instance_for_kind(kind),
                |preset| self.instance_for_preset(preset, kind),
            )
        });
        self.active_provider_id_is_exact = true;
        let Some(provider_id) = repaired else {
            return false;
        };
        self.active_provider_id = Some(provider_id);
        self.active_provider_id_was_repaired = true;
        self.preferences_hydrated && is_from_older_version && provider_id == ProviderId::UNRESOLVED
    }

    /// Explains what to set up when `provider_id` is undecided, or returns `None` when
    /// it is not. Nothing may be sent with an undecided provider.
    pub(crate) fn undecided_provider_message(
        &self,
        provider_id: Option<ProviderId>,
    ) -> Option<String> {
        let kind = self.active_provider;
        // The stored ID has not been checked yet, and it may point at a hosted service.
        if self.preferences_hydrated
            && !(self.providers_loaded && self.presets_loaded)
            && Self::may_be_private(kind)
            && provider_id == self.active_provider_id
        {
            return Some(
                "Nothing was sent. Shale is still loading your providers and presets. Try again \
                 in a moment."
                    .into(),
            );
        }
        if provider_id != Some(ProviderId::UNRESOLVED) {
            return None;
        }
        let name = kind.display_name();
        let choose_in_preset = "In Settings → Presets, choose Edit, select the provider and save. \
                                Or choose a model from the model picker.";
        let preset = self
            .preset_of_selection()
            .or_else(|| self.unrecorded_custom_preset());
        let subject = preset.map_or_else(
            || "The selected model".to_owned(),
            |p| format!("The preset \"{}\"", p.name),
        );
        let reason = match preset.map(|p| &p.default_instance) {
            Some(Some(recorded)) => {
                let moved = self
                    .providers
                    .iter()
                    .find(|c| c.kind == kind && c.id == recorded.provider_id);
                match moved {
                    Some(config) => format!(
                        "{subject} was saved for another address of {}. {choose_in_preset}",
                        config.display_name
                    ),
                    None => format!(
                        "{subject} was saved for a {name} provider that no longer exists. \
                         {choose_in_preset}"
                    ),
                }
            }
            Some(None) if kind == ProviderKind::OpenAiCompatible => {
                format!(
                    "{subject} was saved before Shale recorded its provider. {choose_in_preset}"
                )
            }
            _ if kind == ProviderKind::OpenAiCompatible => format!(
                "It is not known which {name} provider {} belongs to. Choose it again from the \
                 model picker.",
                self.active_model_id
            ),
            _ => {
                let has_several = self
                    .providers
                    .iter()
                    .filter(|c| c.kind == kind && (!kind.is_local() || is_on_local_network(c)))
                    .count()
                    > 1;
                let place = if kind.is_local() {
                    " on this computer or your local network"
                } else {
                    ""
                };
                if has_several {
                    format!(
                        "{subject} fits more than one {name} provider{place}. Choose a model from \
                         the model picker."
                    )
                } else {
                    format!(
                        "{subject} needs a {name} provider{place}. Set one up in Settings → \
                         Providers, or choose another model."
                    )
                }
            }
        };
        Some(format!("Nothing was sent. {reason}"))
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
        let mut state = ShaleUiState {
            presets_loaded: true,
            ..ShaleUiState::default()
        };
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

    /// Restores a saved selection with every load order and returns the provider ID.
    /// `is_exact` is `false` for a row written by an earlier version.
    fn restart(
        saved_id: Option<ProviderId>,
        is_exact: bool,
        preset: &AssistantPreset,
        providers: &[&ProviderConfig],
    ) -> Option<ProviderId> {
        let preferences = CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: preset.default_provider.expect("provider"),
                active_provider_id: saved_id,
                active_provider_id_is_exact: is_exact,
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
    }

    #[test]
    fn restart_never_restores_a_local_preset_onto_a_hosted_endpoint() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let local = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        for custom in [[&hosted, &local], [&local, &hosted]] {
            let providers = [custom[0], custom[1], &ollama];
            // What earlier versions saved after a switch from the hosted endpoint.
            assert_eq!(
                restart(Some(hosted.id), false, &local_private(), &providers),
                Some(ollama.id)
            );
            // Applied, saved and restored by this version.
            let preset = preset_saved_on(&local);
            assert_eq!(
                restart(Some(local.id), true, &preset, &providers),
                Some(local.id)
            );
            // Refused before the restart, and still refused after it.
            let old_preset = AssistantPreset {
                default_instance: None,
                ..preset
            };
            assert_eq!(
                restart(Some(ProviderId::UNRESOLVED), true, &old_preset, &providers),
                Some(ProviderId::UNRESOLVED)
            );
        }
        // The provider was pointed at a hosted address before the restart.
        let moved = ProviderConfig {
            base_url: HOSTED_URL.into(),
            ..local.clone()
        };
        assert_eq!(
            restart(Some(local.id), true, &preset_saved_on(&local), &[&moved]),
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
            // Parsed as the host "ollama.com", which a plain text check misses.
            ("https:/ollama.com", false),
            ("not a url", false),
        ] {
            let config = provider(ProviderKind::Ollama, url);
            assert_eq!(is_on_local_network(&config), expected, "{url}");
        }
    }

    /// A preset for a custom endpoint, saved before presets recorded their provider.
    fn unrecorded_preset() -> AssistantPreset {
        AssistantPreset {
            name: "My vLLM".into(),
            default_provider: Some(ProviderKind::OpenAiCompatible),
            default_model: Some("qwen".into()),
            ..local_private()
        }
    }

    #[test]
    fn custom_endpoint_saved_by_an_earlier_version_is_unknown_until_chosen_again() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let local = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let preset = unrecorded_preset();
        for providers in [[&hosted, &local], [&local, &hosted]] {
            for saved_id in [Some(hosted.id), None] {
                assert_eq!(
                    restart(saved_id, false, &preset, &providers),
                    Some(ProviderId::UNRESOLVED)
                );
            }
            // Chosen by hand in this version, with the same preset still active.
            assert_eq!(
                restart(Some(local.id), true, &preset, &providers),
                Some(local.id)
            );
            // The preset was edited after the update, but the selection was never saved.
            assert_eq!(
                restart(Some(hosted.id), false, &preset_saved_on(&local), &providers),
                Some(local.id)
            );
        }
    }

    #[test]
    fn doubtful_id_of_an_earlier_version_is_replaced_in_the_saved_preferences() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let mut state = state_with(&[&hosted]);
        // Another preset is active by now, but this one left the hosted ID in place.
        let preset = unrecorded_preset();
        state.presets.push(preset);
        let saved = AppPreferences {
            active_provider: ProviderKind::OpenAiCompatible,
            active_provider_id: Some(hosted.id),
            active_model_id: "qwen".into(),
            ..AppPreferences::default()
        };
        let effect = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences: saved });
        assert!(effect.persist_preferences);
        let corrected = state.to_preferences();
        assert_eq!(corrected.active_provider_id, Some(ProviderId::UNRESOLVED));
        assert!(corrected.active_provider_id_is_exact);
        // The engine sends saved preferences back, which must not save them again.
        let effect = state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: corrected,
        });
        assert!(!effect.persist_preferences);
    }

    #[test]
    fn refusal_for_a_moved_gateway_survives_a_restart() {
        let standard = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let gateway = provider(ProviderKind::OpenAi, "http://10.0.0.5:4000/v1");
        let moved = ProviderConfig {
            base_url: HOSTED_URL.into(),
            ..gateway.clone()
        };
        assert_eq!(
            restart(
                Some(ProviderId::UNRESOLVED),
                true,
                &preset_saved_on(&gateway),
                &[&standard, &moved]
            ),
            Some(ProviderId::UNRESOLVED)
        );
    }

    #[test]
    fn quick_ask_never_leaves_a_local_preset_for_a_hosted_provider() {
        let hosted = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        let remote = provider(ProviderKind::Ollama, "http://192.168.1.20:11434");
        let custom = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let load = |state: &mut ShaleUiState, providers: &[&ProviderConfig]| {
            let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
                providers: providers.iter().map(|c| (*c).clone()).collect(),
                configured_keys: vec![ProviderKind::Anthropic],
                configured_provider_ids: vec![hosted.id],
            });
        };

        // Ollama is not running, or runs on another machine that the scan never sees.
        for local in [&ollama, &remote] {
            let mut state = state_with(&[]);
            load(&mut state, &[&hosted, local]);
            // Neither the chat selection nor an earlier pick in Quick Ask may remain.
            select(&mut state, &hosted, "claude-sonnet-5-5");
            state.select_quick_ask_model(Some(hosted.id), hosted.kind, "claude-sonnet-5-5");
            state.apply_preset(&local_private());
            assert!(!state.is_local_provider_online(ProviderKind::Ollama));
            assert_eq!(state.quick_ask.provider, ProviderKind::Ollama);
            assert_eq!(state.quick_ask.provider_id, Some(local.id));
        }

        // An additional window, which gets no scan result.
        let mut window = ShaleUiState::default();
        let preset = local_private();
        let _ = window.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: ProviderKind::Ollama,
                active_provider_id: Some(ollama.id),
                active_provider_id_is_exact: true,
                active_model_id: preset.default_model.clone().expect("model"),
                ..AppPreferences::default()
            },
        });
        // Nothing is known about the saved ID yet, so nothing may be sent.
        assert!(
            window
                .undecided_provider_message(window.quick_ask.provider_id)
                .is_some_and(|message| message.contains("still loading"))
        );
        let _ = window.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: Some(preset.id),
        });
        load(&mut window, &[&hosted, &ollama]);
        assert_eq!(window.quick_ask.provider_id, Some(ollama.id));
        assert_eq!(
            window.undecided_provider_message(window.quick_ask.provider_id),
            None
        );

        // A custom endpoint is removed while its preset is active.
        let mut state = state_with(&[]);
        load(&mut state, &[&hosted, &custom]);
        state.apply_preset(&preset_saved_on(&custom));
        assert_eq!(state.quick_ask.provider_id, Some(custom.id));
        load(&mut state, &[&hosted]);
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        assert_eq!(state.quick_ask.provider_id, Some(ProviderId::UNRESOLVED));
        assert_eq!(state.quick_ask.provider, ProviderKind::OpenAiCompatible);
    }

    #[test]
    fn preset_switched_in_another_window_does_not_inherit_the_previous_provider() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let removed = provider(ProviderKind::OpenAiCompatible, LOCAL_URL);
        let previous = preset_saved_on(&hosted);
        let next = AssistantPreset {
            id: shale_core::PresetId::new(),
            ..preset_saved_on(&removed)
        };
        let mut state = state_with(&[&hosted]);
        state.presets = vec![previous.clone(), next.clone()];
        state.apply_preset(&previous);
        // The other window refused `next`. Its selection arrives before its preset does.
        let _ = state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: ProviderKind::OpenAiCompatible,
                active_provider_id: Some(ProviderId::UNRESOLVED),
                active_provider_id_is_exact: true,
                active_model_id: "qwen".into(),
                ..AppPreferences::default()
            },
        });
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![previous, next.clone()],
            active_preset_id: Some(next.id),
        });
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
    }

    #[test]
    fn refusal_names_the_preset_and_where_to_choose_the_provider() {
        let hosted = provider(ProviderKind::OpenAiCompatible, HOSTED_URL);
        let ollama = ProviderConfig::for_kind(ProviderKind::Ollama);
        let moved_ollama = ProviderConfig {
            base_url: "http://192.168.1.20:11434".into(),
            ..ollama.clone()
        };
        let message = |preset: &AssistantPreset, providers: &[&ProviderConfig]| {
            let mut state = state_with(providers);
            state.presets = vec![preset.clone()];
            state.apply_preset(preset);
            state
                .undecided_provider_message(state.active_provider_id)
                .expect("refused")
        };

        let old = message(&unrecorded_preset(), &[&hosted]);
        assert!(
            old.contains("\"My vLLM\" was saved before Shale recorded"),
            "{old}"
        );
        assert!(old.contains("Settings → Presets, choose Edit"), "{old}");

        let moved = message(&preset_saved_on(&ollama), &[&moved_ollama]);
        assert!(moved.contains("saved for another address"), "{moved}");
        assert!(moved.contains("Settings → Presets"), "{moved}");

        // The preset editor has one button for both, so only the model picker can decide.
        let gateways = [
            &provider(ProviderKind::OpenAi, "https://a.example.com/v1"),
            &provider(ProviderKind::OpenAi, "https://b.example.com/v1"),
        ];
        let preset = AssistantPreset {
            default_provider: Some(ProviderKind::OpenAi),
            ..unrecorded_preset()
        };
        let several = message(&preset, &gateways);
        assert!(several.contains("more than one"), "{several}");
        assert!(several.contains("model picker"), "{several}");
        assert!(!several.contains("Settings → Presets"), "{several}");
    }
}
