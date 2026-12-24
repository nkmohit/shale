//! Decides which provider instance a preset or a restored selection sends to.
//!
//! The engine sends to the instance named by `active_provider_id`. Presets name a
//! provider kind, and several instances can share one, some on this machine and some
//! hosted. Nothing here guesses between them: without a clear match the selection gets
//! [`ProviderId::UNRESOLVED`], which is refused everywhere until the user decides.

use shale_core::{
    AppPreferences, AssistantPreset, EndpointClass, PresetId, PresetInstance, ProviderChoiceError,
    ProviderConfig, ProviderId, ProviderKind, StoredData, only_card_of_kind,
};

use crate::state::ShaleUiState;

/// What did not happen while the stored data is missing, see [`ShaleUiState::loading_message`].
pub(crate) const NOTHING_SENT: &str = "Nothing was sent.";
pub(crate) const NOTHING_CHANGED: &str = "Nothing was changed.";
pub(crate) const NOTHING_SAVED: &str = "Nothing was saved.";
const STILL_LOADING: &str = "Shale is still loading your providers and presets.";

/// Every way in which the selection of a window can get a provider card.
///
/// An ID that was set once and names no card any more, because the card was removed or never
/// decided, must not lead to another card on its own. Only an action that shows the user the
/// provider may do that. All writes go through [`ShaleUiState::fill_in_card`], and
/// `every_way_to_fill_in_a_card_respects_a_removed_provider` has to say for each variant what
/// happens after a removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardSource {
    /// The saved selection was loaded. It is checked right afterwards.
    StoredPreferences,
    /// The user picked a model.
    PickedModel,
    /// The user applied a preset.
    AppliedPreset,
    /// The user selected the provider in the editor of the active preset.
    AnsweredInPreset,
    /// The server that the user picked a model from now has a card at the saved address.
    ScannedServer,
    /// The ID names an existing card that does not fit what the user is shown, or none was ever
    /// saved. Earlier versions did both.
    MismatchedId,
    /// The card is gone, but another one of Ollama or LM Studio at a local address fits.
    LocalRuntime,
    /// The untouched default of a new installation gave way to a provider that can answer, see
    /// [`crate::fallback`]. Nobody has chosen a card before.
    StandIn,
}

/// Returns whether a preset that names only the kind may use `config`. A preset for a local
/// kind promises that prompts stay on this computer or the local network.
fn fits_preset_kind(config: &ProviderConfig, kind: ProviderKind) -> bool {
    config.kind == kind && (!kind.is_local() || config.endpoint_class() == EndpointClass::Local)
}

impl ShaleUiState {
    /// Returns the instance `preset` sends to, where `kind` is its default provider.
    ///
    /// - A preset that recorded its instance uses only that one, at the same address.
    /// - A preset that ships with Shale means the provider in general, see
    ///   [`Self::instance_for_builtin_preset`].
    /// - Any other preset was saved for one certain instance by a version that did not record
    ///   it. Only the user knows which, unless a single one can be meant.
    pub(crate) fn instance_for_preset(
        &self,
        preset: &AssistantPreset,
        kind: ProviderKind,
    ) -> ProviderId {
        self.instance_for_preset_after(preset, kind, self.active_provider_id)
    }

    /// [`Self::instance_for_preset`] for a selection that used the instance `current` before.
    pub(crate) fn instance_for_preset_after(
        &self,
        preset: &AssistantPreset,
        kind: ProviderKind,
        current: Option<ProviderId>,
    ) -> ProviderId {
        // Before the stored providers arrive, only the built-in defaults are known.
        if !self.providers_loaded {
            return ProviderId::UNRESOLVED;
        }
        let config = match &preset.default_instance {
            Some(recorded) => self
                .providers
                .iter()
                .find(|c| c.kind == kind && recorded.matches(c)),
            // Custom endpoints have nothing in common but the protocol, so the kind alone
            // never decides.
            None if kind == ProviderKind::OpenAiCompatible => None,
            None if preset.is_unchanged_builtin() => {
                return self.instance_for_builtin_preset(kind, current);
            }
            None => {
                only_card_of_kind(&self.providers, kind).filter(|c| c.accepts_unnamed_requests())
            }
        };
        config
            .filter(|c| !preset.stays_local() || c.endpoint_class() == EndpointClass::Local)
            .map_or(ProviderId::UNRESOLVED, |c| c.id)
    }

    /// Returns the instance for a preset that ships with Shale.
    ///
    /// The active instance is kept if it fits. Otherwise the choice must be clear: the
    /// one instance at the provider's standard address, or the only instance. Local
    /// kinds never resolve to a hosted address.
    fn instance_for_builtin_preset(
        &self,
        kind: ProviderKind,
        current: Option<ProviderId>,
    ) -> ProviderId {
        let candidates: Vec<ProviderConfig> = self
            .providers
            .iter()
            .filter(|c| fits_preset_kind(c, kind))
            .cloned()
            .collect();
        if let Some(active) = candidates.iter().find(|c| Some(c.id) == current) {
            return active.id;
        }
        let standard: Vec<ProviderConfig> = candidates
            .iter()
            .filter(|c| {
                c.effective_base_url().trim_end_matches('/')
                    == kind.default_base_url().trim_end_matches('/')
            })
            .cloned()
            .collect();
        only_card_of_kind(&standard, kind)
            .or_else(|| only_card_of_kind(&candidates, kind))
            .map_or(ProviderId::UNRESOLVED, |c| c.id)
    }

    /// Returns the active instance in the form a new preset records it.
    pub(crate) fn active_instance(&self) -> Option<PresetInstance> {
        self.active_card().map(PresetInstance::of)
    }

    fn active_card(&self) -> Option<&ProviderConfig> {
        self.providers
            .iter()
            .find(|c| Some(c.id) == self.active_provider_id && c.kind == self.active_provider)
    }

    /// Returns whether a provider of `kind` may have been chosen to keep prompts private.
    /// Nothing else may stand in for such a provider.
    fn may_be_private(kind: ProviderKind) -> bool {
        kind.is_local() || kind == ProviderKind::OpenAiCompatible
    }

    /// Returns whether Quick Ask has to use the provider of the chat, ready or not.
    ///
    /// A provider that the user picked or that the preset names is never replaced, and neither
    /// is one that may be private. That leaves the untouched default of a new installation,
    /// where the provider that has a key may stand in.
    pub(crate) fn must_keep_chat_provider(&self) -> bool {
        self.model_params.local_only
            || self.active_provider_id.is_some()
            || self.active_model_was_picked
            || Self::may_be_private(self.active_provider)
            || self.preset_of_selection().is_some()
            || match self.active_request_provider_id() {
                // An imported "OpenAI" card can be a server on this computer.
                Ok(id) => self
                    .providers
                    .iter()
                    .any(|c| Some(c.id) == id && c.endpoint_class() == EndpointClass::Local),
                Err(_) => true,
            }
    }

    /// The one place that gives the selection a card.
    pub(crate) fn fill_in_card(&mut self, provider_id: Option<ProviderId>, source: CardSource) {
        let previous_id = std::mem::replace(&mut self.active_provider_id, provider_id);
        match source {
            CardSource::StoredPreferences => self.provider_id_before_repair = None,
            CardSource::PickedModel | CardSource::ScannedServer | CardSource::AppliedPreset => {
                self.active_provider_id_is_exact = true;
                self.active_model_was_picked = source != CardSource::AppliedPreset;
                self.provider_id_before_repair = None;
                self.preset_with_open_answer = None;
            }
            CardSource::StandIn => {
                self.active_provider_id_is_exact = true;
                self.active_model_was_picked = false;
                self.provider_id_before_repair = None;
            }
            CardSource::AnsweredInPreset | CardSource::MismatchedId | CardSource::LocalRuntime => {
                self.provider_id_before_repair.get_or_insert(previous_id);
            }
        }
    }

    /// Puts back the card of a selection that was parked or belongs to a chat, with its marks.
    /// Nothing is decided here, so this is no [`CardSource`].
    pub(crate) fn put_back_card(
        &mut self,
        provider_id: Option<ProviderId>,
        is_exact: bool,
        was_picked: bool,
        before_repair: Option<Option<ProviderId>>,
    ) {
        self.active_provider_id = provider_id;
        self.active_provider_id_is_exact = is_exact;
        self.active_model_was_picked = was_picked;
        self.provider_id_before_repair = before_repair;
    }

    /// Stores the provider that `preset` just chose, where `kind` is its default provider.
    pub(crate) fn set_provider_of_applied_preset(
        &mut self,
        preset: &AssistantPreset,
        kind: ProviderKind,
    ) {
        let provider_id = self.instance_for_preset(preset, kind);
        self.fill_in_card(Some(provider_id), CardSource::AppliedPreset);
    }

    /// Returns whether the stored providers, presets and preferences have all arrived.
    ///
    /// Until then only the built-in defaults are known, and they cannot tell a server on this
    /// computer from the hosted service of the same kind. So no preset or model can be chosen
    /// and nothing can be sent.
    pub(crate) fn is_everything_loaded(&self) -> bool {
        [
            StoredData::Providers,
            StoredData::Presets,
            StoredData::Preferences,
        ]
        .into_iter()
        .all(|data| self.is_loaded(data))
    }

    fn is_loaded(&self, data: StoredData) -> bool {
        match data {
            StoredData::Providers => self.providers_loaded,
            StoredData::Presets => self.presets_loaded,
            StoredData::Preferences => self.preferences_hydrated,
        }
    }

    /// Notes that the engine could not read `data`, so that the user is not told to wait for it.
    pub(crate) fn note_unreadable_data(&mut self, data: StoredData, reason: String) {
        self.unreadable_data.retain(|(known, _)| *known != data);
        self.unreadable_data.push((data, reason));
    }

    /// Explains why nothing can be chosen or sent yet, or returns `None` once everything is
    /// loaded. The text starts with `consequence`.
    pub(crate) fn loading_message(&self, consequence: &str) -> Option<String> {
        if self.is_everything_loaded() {
            return None;
        }
        let unreadable = self
            .unreadable_data
            .iter()
            .find(|(data, _)| !self.is_loaded(*data));
        Some(match unreadable {
            Some((data, reason)) => format!(
                "{consequence} Shale could not read your {}: {}. Quit Shale and open it \
                 again. If that does not help, check that your disk has free space and that \
                 Shale may read its data folder.",
                data.label(),
                reason.trim_end_matches('.')
            ),
            None => format!(
                "{consequence} {STILL_LOADING} Try again in a moment. If your system asks for \
                 access to your keychain, answer that first."
            ),
        })
    }

    /// Drops the text of [`Self::loading_message`] from Quick Ask once it is no longer true.
    pub(crate) fn clear_quick_ask_loading_message(&mut self) {
        let is_outdated = self.is_everything_loaded()
            && self.quick_ask.error.as_ref().is_some_and(|error| {
                [NOTHING_SENT, NOTHING_CHANGED].iter().any(|consequence| {
                    error
                        .strip_prefix(consequence)
                        .is_some_and(|rest| rest.trim_start().starts_with(STILL_LOADING))
                })
            });
        if is_outdated {
            self.quick_ask.error = None;
        }
    }

    /// Restores the provider of a saved selection. Call this before the rest of the selection
    /// is replaced.
    pub(crate) fn restore_provider_id(&mut self, preferences: &AppPreferences) {
        // The engine also sends back what this window has just saved.
        let is_unchanged = preferences.active_provider_id == self.active_provider_id
            && preferences.active_provider == self.active_provider
            && preferences.active_model_id == self.active_model_id
            && !preferences.active_model_was_picked;
        if !is_unchanged {
            self.preset_with_open_answer = None;
        }
        self.active_provider_id_is_exact = preferences.active_provider_id_is_exact;
        self.active_model_was_picked = preferences.active_model_was_picked;
        self.fill_in_card(
            preferences.active_provider_id,
            CardSource::StoredPreferences,
        );
    }

    /// Returns whether `edited` names another provider for the active preset, which answers the
    /// question for an undecided selection.
    fn answers_question(&self, edited: &AssistantPreset) -> bool {
        self.active_preset().is_some_and(|previous| {
            previous.id == edited.id
                && edited.default_instance.is_some()
                && edited.default_instance != previous.default_instance
        })
    }

    /// Notes an edit of the active preset that this window is about to save. Call this before
    /// `edited` replaces the preset. It counts as an answer once the engine has saved it.
    pub(crate) fn note_edited_preset(&mut self, edited: &AssistantPreset) {
        if self.with_default_selection(|state| state.answers_question(edited)) {
            self.unsaved_answer = edited.default_instance.clone().map(|i| (edited.id, i));
        }
    }

    /// Notes whether the stored presets answer the question. Call this before they replace the
    /// presets of this window.
    pub(crate) fn note_stored_presets(&mut self, stored: &[AssistantPreset]) {
        let unsaved = self.unsaved_answer.take();
        let Some(preset) = stored.iter().find(|p| Some(p.id) == self.active_preset_id) else {
            return;
        };
        let is_answer = match unsaved {
            // If the save failed, the stored preset is still the one from before the edit.
            Some((id, instance)) if id == preset.id => {
                preset.default_instance.as_ref() == Some(&instance)
            }
            // Edited in another window.
            _ => self.answers_question(preset),
        };
        if is_answer {
            self.preset_with_open_answer = Some(preset.id);
        }
    }

    /// Stores the provider of a model that the user just picked by hand. It counts more than
    /// what the active preset recorded, also after a restart.
    pub(crate) fn set_picked_provider_id(&mut self, provider_id: Option<ProviderId>) {
        self.fill_in_card(provider_id, CardSource::PickedModel);
    }

    /// Drops what was derived from the active preset before another one, applied in a
    /// different window, takes its place. Call this once `next` is among the presets.
    pub(crate) fn forget_choices_of_previous_preset(&mut self, next: Option<PresetId>) {
        self.quick_ask.custom_model_selected = false;
        let Some(saved_id) = self.provider_id_before_repair else {
            return;
        };
        // The preferences of the other window can arrive before its preset. The ID in them was
        // then corrected for the previous preset, although it is what `next` chose.
        self.fill_in_card(saved_id, CardSource::StoredPreferences);
        let kind = self.active_provider;
        let is_choice_of_next = self
            .presets
            .iter()
            .find(|p| Some(p.id) == next && self.is_selected_by(p))
            .is_some_and(|p| Some(self.instance_for_preset(p, kind)) == saved_id);
        if !is_choice_of_next {
            self.active_provider_id = Some(ProviderId::UNRESOLVED);
        }
    }

    /// Returns the preset the current selection comes from: the active one, as long as
    /// the user has not picked a model since.
    fn preset_of_selection(&self) -> Option<&AssistantPreset> {
        // Only a pick from a scanned server has an address.
        if self.active_model_was_picked || self.active_scanned_url.is_some() {
            return None;
        }
        self.active_preset().filter(|p| self.is_selected_by(p))
    }

    /// Returns a preset for the current provider kind and model that was saved before presets
    /// recorded their provider, if more than one provider can be meant. Such a preset left the
    /// previous ID in place, so it also casts doubt on a selection saved by an earlier version
    /// when another preset is active by now.
    fn ambiguous_unrecorded_preset(&self) -> Option<&AssistantPreset> {
        if self.active_model_was_picked || !self.has_several_instances(self.active_provider) {
            return None;
        }
        self.presets.iter().find(|p| {
            p.default_instance.is_none() && self.is_selected_by(p) && !p.is_unchanged_builtin()
        })
    }

    /// Returns whether the kind alone does not say which provider is meant. For custom
    /// endpoints it never does: the one that was meant may be gone.
    fn has_several_instances(&self, kind: ProviderKind) -> bool {
        kind == ProviderKind::OpenAiCompatible
            || self
                .providers
                .iter()
                .filter(|c| c.kind == kind && c.has_endpoint())
                .count()
                > 1
    }

    fn is_selected_by(&self, preset: &AssistantPreset) -> bool {
        preset.default_provider == Some(self.active_provider)
            && preset
                .default_model
                .as_ref()
                .is_none_or(|model| *model == self.active_model_id)
    }

    /// Returns whether the active ID can be what `preset` chose.
    fn active_id_fits(&self, preset: &AssistantPreset) -> bool {
        let kind = self.active_provider;
        if self.active_provider_id.is_none() {
            // Without an ID, the rule for requests decides about hosted kinds.
            return preset.default_instance.is_none() && !Self::may_be_private(kind);
        }
        // Undecided, removed, or of another kind than the user is shown.
        let Some(card) = self.active_card() else {
            return false;
        };
        match &preset.default_instance {
            Some(recorded) if recorded.provider_id == card.id => recorded.matches(card),
            // The preset was edited since. Earlier versions left IDs of other providers over.
            Some(_) => self.active_provider_id_is_exact,
            None => !kind.is_local() || fits_preset_kind(card, kind),
        }
    }

    /// Corrects a selection that would send somewhere else than the user is shown.
    ///
    /// Runs whenever preferences, providers or presets arrive, in any order, and decides
    /// once providers and presets are both known. It covers selections saved by versions
    /// that kept the previous instance after a preset switch, instances that were removed,
    /// and instances whose address changed since the preset was applied.
    ///
    /// An ID that names no card stays undecided until the user acts, even if only one provider
    /// is left: that one can be hosted while the removed one ran on this computer. The one
    /// exception is a preset for Ollama or LM Studio with a fitting card at a local address.
    /// A model that the user picked by hand is never moved to another provider.
    ///
    /// Returns `true` when the preferences must be saved so that a restart does not trust
    /// the ID of an earlier version again, or does not repeat an answered question.
    #[must_use]
    pub(crate) fn repair_active_provider_id(&mut self) -> bool {
        if !self.providers_loaded || !self.presets_loaded {
            return false;
        }
        let is_from_older_version = !self.active_provider_id_is_exact;
        let preset = self.preset_of_selection();
        let has_recorded_preset = preset.is_some_and(|p| p.default_instance.is_some());
        let is_doubtful = is_from_older_version
            && !has_recorded_preset
            && self.ambiguous_unrecorded_preset().is_some();
        let names_no_card = self
            .active_provider_id
            .is_some_and(|id| !self.providers.iter().any(|c| c.id == id));
        let is_answered = self.active_preset_id.is_some()
            && self.preset_with_open_answer == self.active_preset_id;
        let kind = self.active_provider;
        let repaired = if is_doubtful {
            Some((ProviderId::UNRESOLVED, CardSource::MismatchedId))
        } else if names_no_card {
            Some(match preset {
                Some(preset) if is_answered => (
                    self.instance_for_preset(preset, kind),
                    CardSource::AnsweredInPreset,
                ),
                Some(preset) if kind.is_local() => {
                    let id = self.instance_for_preset(preset, kind);
                    let is_local = self
                        .providers
                        .iter()
                        .any(|c| c.id == id && c.endpoint_class() == EndpointClass::Local);
                    let id = if is_local { id } else { ProviderId::UNRESOLVED };
                    (id, CardSource::LocalRuntime)
                }
                _ => (ProviderId::UNRESOLVED, CardSource::MismatchedId),
            })
        } else {
            preset
                .filter(|p| !self.active_id_fits(p))
                .map(|p| (self.instance_for_preset(p, kind), CardSource::MismatchedId))
        };
        if is_answered {
            self.preset_with_open_answer = None;
        }
        // Before the stored preferences arrive, this is not yet what an earlier version saved.
        if self.preferences_hydrated {
            self.active_provider_id_is_exact = true;
        }
        let Some((provider_id, source)) = repaired else {
            return false;
        };
        self.fill_in_card(Some(provider_id), source);
        let must_be_saved = if provider_id == ProviderId::UNRESOLVED {
            is_from_older_version
        } else {
            source == CardSource::AnsweredInPreset
        };
        self.preferences_hydrated && must_be_saved
    }

    /// [`Self::undecided_provider_message`] for Quick Ask. A model picked there has nothing to
    /// do with the preset, so the rule for requests explains it.
    pub(crate) fn undecided_quick_ask_message(&self) -> Option<String> {
        if self.quick_ask.custom_model_selected {
            return self.loading_message(NOTHING_SENT);
        }
        self.undecided_provider_message(self.quick_ask.provider_id)
    }

    /// Explains what to set up when `provider_id` is undecided, or returns `None` when
    /// it is not. Nothing may be sent with an undecided provider.
    pub(crate) fn undecided_provider_message(
        &self,
        provider_id: Option<ProviderId>,
    ) -> Option<String> {
        let kind = self.active_provider;
        if let Some(message) = self.loading_message(NOTHING_SENT) {
            return Some(message);
        }
        if provider_id != Some(ProviderId::UNRESOLVED) {
            return None;
        }
        if self.active_scanned_url.is_some() {
            return Some(ProviderChoiceError::NotSetUp(kind).to_string());
        }
        let name = kind.display_name();
        let preset = self
            .preset_of_selection()
            .or_else(|| self.ambiguous_unrecorded_preset());
        let Some(preset) = preset else {
            return Some(format!(
                "Nothing was sent. The {name} provider chosen for {} is unknown or was removed. \
                 Choose the model again from the model picker. If a scan found its server, first \
                 open Settings → Providers, click Discover local models and then Install next to \
                 the server.",
                self.active_model_id
            ));
        };
        // The preset could be used, so what is missing is the provider it was used with.
        let usable = self.instance_for_preset(preset, kind);
        if let Some(card) = self.providers.iter().find(|c| c.id == usable) {
            let place = match card.endpoint_class() {
                EndpointClass::Local => "on this computer or your local network",
                EndpointClass::Hosted => "a hosted service",
            };
            return Some(format!(
                "Nothing was sent. The {name} provider in use was removed or changed, and Shale \
                 does not switch to another one on its own. Choose a model from the model picker, \
                 or apply the preset \"{}\" again to use {} ({place}).",
                preset.name, card.display_name
            ));
        }
        let subject = format!("The preset \"{}\"", preset.name);
        let choose_in_preset = "In Settings → Presets, choose Edit, select the provider and save. \
                                Or choose a model from the model picker.";
        let reason = match &preset.default_instance {
            Some(recorded) => {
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
            None if preset.is_unchanged_builtin() => {
                let fitting = self.providers.iter().filter(|c| fits_preset_kind(c, kind));
                if fitting.count() > 1 {
                    format!("{subject} fits more than one {name} provider. {choose_in_preset}")
                } else {
                    Self::provider_needed(&subject, kind)
                }
            }
            None if kind == ProviderKind::OpenAiCompatible => format!(
                "{subject} was saved before Shale recorded its provider. {choose_in_preset}"
            ),
            None if self.has_several_instances(kind) => format!(
                "{subject} was saved before Shale recorded its provider, and you have more than \
                 one {name} provider. {choose_in_preset}"
            ),
            None => Self::provider_needed(&subject, kind),
        };
        Some(format!("Nothing was sent. {reason}"))
    }

    fn provider_needed(subject: &str, kind: ProviderKind) -> String {
        let name = kind.display_name();
        let place = if kind.is_local() {
            " on this computer or your local network"
        } else {
            ""
        };
        format!(
            "{subject} needs a provider for {name}{place}. Set one up in Settings → Providers, or \
             choose another model."
        )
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
        let mut state = ShaleUiState::loaded();
        load_providers(&mut state, providers);
        state
    }

    fn load_providers(state: &mut ShaleUiState, providers: &[&ProviderConfig]) {
        let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
            providers: providers.iter().map(|c| (*c).clone()).collect(),
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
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
            session_only_provider_ids: Vec::new(),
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
                session_only_provider_ids: Vec::new(),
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
        assert!(several.contains("Settings → Presets"), "{several}");
    }

    #[test]
    fn removed_provider_chosen_by_hand_is_not_replaced() {
        let standard = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let gateway = provider(ProviderKind::OpenAi, "http://10.0.0.5:4000/v1");
        let mut state = state_with(&[&standard, &gateway]);
        select(&mut state, &gateway, "gpt");
        for _ in 0..2 {
            load_providers(&mut state, &[&standard]);
            assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        }
        let message = state
            .undecided_provider_message(state.active_provider_id)
            .expect("refused");
        assert!(message.contains("was removed"), "{message}");
    }

    /// Sends the preferences to a new window, as after a restart.
    fn reopen(
        state: &ShaleUiState,
        preset: &AssistantPreset,
        providers: &[&ProviderConfig],
    ) -> ShaleUiState {
        let json = serde_json::to_string(&state.to_preferences()).expect("save");
        let mut reopened = ShaleUiState::default();
        let _ = reopened.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: serde_json::from_str(&json).expect("load"),
        });
        let _ = reopened.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: Some(preset.id),
        });
        load_providers(&mut reopened, providers);
        reopened
    }

    fn assert_nothing_is_sent(state: &ShaleUiState) {
        assert_eq!(state.active_provider_id, Some(ProviderId::UNRESOLVED));
        assert!(state.active_request_provider_id().is_err());
        assert!(state.quick_ask_request_provider_id().is_err());
    }

    #[test]
    fn older_preset_of_a_built_in_kind_asks_when_two_providers_can_be_meant() {
        let claude = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let pairs = [
            (
                ProviderConfig::for_kind(ProviderKind::OpenAi),
                provider(ProviderKind::OpenAi, "https://llm.corp.example/v1"),
            ),
            (
                ProviderConfig::for_kind(ProviderKind::Ollama),
                provider(ProviderKind::Ollama, "https://ollama.example.com"),
            ),
        ];
        for (standard, other) in &pairs {
            let preset = AssistantPreset {
                id: shale_core::PresetId::new(),
                default_provider: Some(standard.kind),
                ..unrecorded_preset()
            };
            let providers = [&claude, standard, other];
            for current in providers {
                let mut state = state_with(&providers);
                state.presets = vec![preset.clone()];
                select(&mut state, current, "other");
                state.apply_preset(&preset);
                assert_nothing_is_sent(&state);
                let message = state
                    .undecided_provider_message(state.active_provider_id)
                    .expect("refused");
                assert!(message.contains("more than one"), "{message}");

                // The answer counts, also after a restart.
                select(&mut state, other, "qwen");
                for state in [&state, &reopen(&state, &preset, &providers)] {
                    assert_eq!(state.active_request_provider_id(), Ok(Some(other.id)));
                    assert_eq!(state.quick_ask_request_provider_id(), Ok(Some(other.id)));
                }
            }
            // Whatever an earlier version saved with this preset may be a guess.
            for saved_id in [Some(standard.id), Some(other.id)] {
                assert_eq!(
                    restart(saved_id, false, &preset, &providers),
                    Some(ProviderId::UNRESOLVED)
                );
            }
            // With a single provider there is nothing to ask.
            let mut state = state_with(&[&claude, standard]);
            state.apply_preset(&preset);
            assert_eq!(state.active_provider_id, Some(standard.id));
        }
    }

    #[test]
    fn shipped_preset_still_means_the_standard_provider() {
        let claude = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let standard = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let gateway = provider(ProviderKind::OpenAi, "https://llm.corp.example/v1");
        let preset = builtin_presets()
            .into_iter()
            .find(|p| p.default_provider == Some(ProviderKind::OpenAi))
            .expect("shipped OpenAI preset");
        let mut state = state_with(&[&claude, &gateway, &standard]);
        select(&mut state, &claude, "claude-sonnet-5-5");
        state.apply_preset(&preset);
        assert_eq!(state.active_provider_id, Some(standard.id));

        // After the user gave it a model of the gateway, it is a preset like any other.
        let edited = AssistantPreset {
            default_model: Some("corp-model".into()),
            ..preset
        };
        state.apply_preset(&edited);
        assert_nothing_is_sent(&state);
    }

    #[test]
    fn model_chosen_again_after_an_address_change_works() {
        for kind in [
            ProviderKind::OpenAiCompatible,
            ProviderKind::Ollama,
            ProviderKind::OpenAi,
        ] {
            let original = provider(kind, LOCAL_URL);
            let moved = ProviderConfig {
                base_url: "http://192.168.1.30:8000/v1".into(),
                ..original.clone()
            };
            let with_model = preset_saved_on(&original);
            let without_model = AssistantPreset {
                default_model: None,
                ..with_model.clone()
            };
            for preset in [with_model, without_model] {
                let mut state = state_with(&[&original]);
                state.presets = vec![preset.clone()];
                select(&mut state, &original, "qwen");
                state.apply_preset(&preset);
                assert_eq!(state.active_request_provider_id(), Ok(Some(original.id)));
                load_providers(&mut state, &[&moved]);
                assert_nothing_is_sent(&state);

                select(&mut state, &moved, "qwen");
                // The engine sends saved preferences back, and providers reload at any time.
                let preferences = state.to_preferences();
                let _ = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
                load_providers(&mut state, &[&moved]);
                for state in [&state, &reopen(&state, &preset, &[&moved])] {
                    assert_eq!(state.active_request_provider_id(), Ok(Some(moved.id)));
                    assert_eq!(state.quick_ask_request_provider_id(), Ok(Some(moved.id)));
                }

                // The preset itself still names the old address.
                state.apply_preset(&preset);
                assert_nothing_is_sent(&state);
            }
        }
    }

    #[test]
    fn hosted_ollama_picked_under_local_private_ends_its_promise_and_is_not_swapped() {
        let hosted = provider(ProviderKind::Ollama, "https://ollama.example.com");
        let local = ProviderConfig::for_kind(ProviderKind::Ollama);
        let preset = local_private();
        let model = preset.default_model.clone().expect("model");
        let mut state = state_with(&[&hosted, &local]);
        state.presets = vec![preset.clone()];
        state.apply_preset(&preset);
        select(&mut state, &hosted, &model);
        for state in [&state, &reopen(&state, &preset, &[&hosted, &local])] {
            assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));
            assert!(!state.model_params.local_only);
            assert!(state.nameable_preset().is_none());
        }
    }

    #[test]
    fn quick_ask_keeps_a_chosen_provider_without_a_key() {
        let claude = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let openai = ProviderConfig::for_kind(ProviderKind::OpenAi);
        let on_this_computer = provider(ProviderKind::OpenAi, "http://localhost:9000/v1");
        let load = |state: &mut ShaleUiState, card: &ProviderConfig| {
            let _ = state.apply_core_event(CoreEvent::ProvidersUpdated {
                providers: vec![claude.clone(), card.clone()],
                configured_keys: vec![ProviderKind::Anthropic],
                configured_provider_ids: vec![claude.id],
                session_only_provider_ids: Vec::new(),
            });
        };
        for card in [&openai, &on_this_computer] {
            let mut picked = state_with(&[]);
            load(&mut picked, card);
            select(&mut picked, card, "qwen");
            let mut from_preset = state_with(&[]);
            load(&mut from_preset, card);
            from_preset.apply_preset(&preset_saved_on(card));
            for state in [picked, from_preset] {
                assert_eq!(state.quick_ask.provider_id, Some(card.id));
                assert_eq!(state.quick_ask.provider, ProviderKind::OpenAi);
            }
        }

        // Saved without an ID by an earlier version. That was a choice too. Only the untouched
        // default of a new installation gives way, see `crate::fallback`.
        let mut state = state_with(&[]);
        state.active_provider = ProviderKind::OpenAi;
        state.active_model_id = "qwen".into();
        load(&mut state, &on_this_computer);
        assert_eq!(state.quick_ask.provider, ProviderKind::OpenAi);
        load(&mut state, &openai);
        assert_eq!(state.quick_ask.provider, ProviderKind::OpenAi);
    }

    /// The built-in OpenAI provider and a server on this computer imported as "OpenAI".
    fn hosted_and_local_openai() -> (ProviderConfig, ProviderConfig) {
        (
            ProviderConfig::for_kind(ProviderKind::OpenAi),
            provider(ProviderKind::OpenAi, "http://localhost:9000/v1"),
        )
    }

    /// A preset of a built-in kind, saved before presets recorded their provider.
    fn unrecorded_preset_of(kind: ProviderKind) -> AssistantPreset {
        AssistantPreset {
            id: shale_core::PresetId::new(),
            default_provider: Some(kind),
            ..unrecorded_preset()
        }
    }

    fn update_preset(state: &mut ShaleUiState, preset: &AssistantPreset) -> bool {
        let effect = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![preset.clone()],
            active_preset_id: Some(preset.id),
        });
        effect.persist_preferences
    }

    /// Checks that a removed provider is not replaced by `left`, now or after a restart, until
    /// the user applies the preset again.
    fn assert_asks_after_removal(
        state: &mut ShaleUiState,
        preset: &AssistantPreset,
        left: &ProviderConfig,
    ) {
        for _ in 0..2 {
            load_providers(state, &[left]);
            assert_nothing_is_sent(state);
        }
        let mut reopened = reopen(state, preset, &[left]);
        for state in [state, &mut reopened] {
            assert_nothing_is_sent(state);
            let message = state
                .undecided_provider_message(state.active_provider_id)
                .expect("refused");
            assert!(message.contains("in use was removed"), "{message}");
            assert!(message.contains("apply the preset"), "{message}");
            assert!(message.contains("a hosted service"), "{message}");
            assert!(!message.contains("Set one up"), "{message}");

            state.apply_preset(preset);
            assert_eq!(state.active_request_provider_id(), Ok(Some(left.id)));
        }
    }

    #[test]
    fn shipped_preset_kept_on_a_removed_local_server_asks() {
        let (hosted, local) = hosted_and_local_openai();
        let preset = builtin_presets()
            .into_iter()
            .find(|p| p.default_provider == Some(ProviderKind::OpenAi))
            .expect("shipped OpenAI preset");
        let mut state = state_with(&[&hosted, &local]);
        state.presets = vec![preset.clone()];
        select(&mut state, &local, "qwen");
        state.apply_preset(&preset);
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));

        // Removed, and the app was closed before anything else was saved.
        assert_nothing_is_sent(&reopen(&state, &preset, &[&hosted]));
        assert_asks_after_removal(&mut state, &preset, &hosted);
    }

    #[test]
    fn older_preset_whose_provider_was_removed_before_the_update_asks() {
        let (hosted, local) = hosted_and_local_openai();
        let preset = unrecorded_preset_of(ProviderKind::OpenAi);
        // The row of the earlier version, and then the one that this version saved.
        for (saved_id, is_exact) in [(local.id, false), (ProviderId::UNRESOLVED, true)] {
            assert_eq!(
                restart(Some(saved_id), is_exact, &preset, &[&hosted]),
                Some(ProviderId::UNRESOLVED)
            );
        }
        let mut state = state_with(&[&hosted]);
        update_preset(&mut state, &preset);
        let effect = state.apply_core_event(CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: ProviderKind::OpenAi,
                active_provider_id: Some(local.id),
                active_model_id: "qwen".into(),
                ..AppPreferences::default()
            },
        });
        assert!(effect.persist_preferences);
        assert_asks_after_removal(&mut state, &preset, &hosted);
    }

    #[test]
    fn removing_one_of_two_providers_does_not_answer_the_question() {
        let (hosted, local) = hosted_and_local_openai();
        let preset = unrecorded_preset_of(ProviderKind::OpenAi);
        let mut state = state_with(&[&hosted, &local]);
        state.presets = vec![preset.clone()];
        select(&mut state, &local, "qwen");
        state.apply_preset(&preset);
        assert_nothing_is_sent(&state);
        assert_nothing_is_sent(&reopen(&state, &preset, &[&hosted]));
        assert_asks_after_removal(&mut state, &preset, &hosted);
    }

    /// The provider of a preset was removed and a hosted one is left. Each way to fill in a card
    /// has a row here. The `match` makes a new [`CardSource`] fail to compile until it has one.
    #[test]
    fn every_way_to_fill_in_a_card_respects_a_removed_provider() {
        let (hosted, local) = hosted_and_local_openai();
        let claude = ProviderConfig::for_kind(ProviderKind::Anthropic);
        let hosted_ollama = provider(ProviderKind::Ollama, "https://ollama.example.com");
        let other_ollama = provider(ProviderKind::Ollama, "http://192.168.1.20:11434");
        let preset = unrecorded_preset_of(ProviderKind::OpenAi);
        let answered = AssistantPreset {
            default_instance: Some(PresetInstance::of(&hosted)),
            ..preset.clone()
        };
        let removed_ollama = |preset: &AssistantPreset, left: &[&ProviderConfig]| {
            let mut state = state_with(&[&ProviderConfig::for_kind(ProviderKind::Ollama)]);
            state.presets = vec![preset.clone()];
            state.apply_preset(preset);
            assert!(state.active_request_provider_id().is_ok());
            load_providers(&mut state, left);
            state
        };
        for source in [
            CardSource::StoredPreferences,
            CardSource::PickedModel,
            CardSource::AppliedPreset,
            CardSource::AnsweredInPreset,
            CardSource::ScannedServer,
            CardSource::MismatchedId,
            CardSource::LocalRuntime,
            CardSource::StandIn,
        ] {
            let mut state = state_with(&[&hosted, &local, &claude]);
            state.presets = vec![preset.clone()];
            state.preferences_hydrated = true;
            select(&mut state, &local, "qwen");
            state.active_model_was_picked = false;
            update_preset(&mut state, &preset);
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
            let mut left = vec![&hosted, &claude];
            load_providers(&mut state, &left);
            assert_nothing_is_sent(&state);

            // What the path does, and the only card it may lead to.
            let mut active_preset = preset.clone();
            let expected = match source {
                CardSource::StoredPreferences => {
                    let preferences = state.to_preferences();
                    let _ = state.apply_core_event(CoreEvent::PreferencesLoaded { preferences });
                    None
                }
                CardSource::PickedModel => {
                    select(&mut state, &hosted, "qwen");
                    Some(hosted.id)
                }
                CardSource::AppliedPreset => {
                    state.apply_preset(&preset);
                    Some(hosted.id)
                }
                CardSource::AnsweredInPreset => {
                    active_preset = answered.clone();
                    // The window with the preset editor saves the answer.
                    update_preset(&mut state, &answered);
                    Some(hosted.id)
                }
                CardSource::ScannedServer => {
                    // Only a card at the address of the server fits, and there is none.
                    state.active_scanned_url = Some("http://localhost:9000/v1".into());
                    load_providers(&mut state, &left);
                    None
                }
                CardSource::MismatchedId => {
                    assert!(!update_preset(&mut state, &preset));
                    None
                }
                CardSource::StandIn => {
                    // Only the untouched default gives way, and a removed card was a choice.
                    state.configured_provider_ids = vec![claude.id];
                    state.sync_active_model();
                    None
                }
                CardSource::LocalRuntime => {
                    left = vec![&hosted_ollama];
                    active_preset = unrecorded_preset_of(ProviderKind::Ollama);
                    for preset in [&local_private(), &active_preset] {
                        assert_nothing_is_sent(&removed_ollama(preset, &[&hosted_ollama]));
                        let moved = removed_ollama(preset, &[&other_ollama]);
                        for state in [&moved, &reopen(&moved, preset, &[&other_ollama])] {
                            let id = state.active_request_provider_id();
                            assert_eq!(id, Ok(Some(other_ollama.id)));
                        }
                    }
                    state = removed_ollama(&active_preset, &left);
                    None
                }
            };
            for state in [&state, &reopen(&state, &active_preset, &left)] {
                match expected {
                    Some(id) => {
                        assert_eq!(
                            state.active_request_provider_id(),
                            Ok(Some(id)),
                            "{source:?}"
                        );
                    }
                    None => assert_nothing_is_sent(state),
                }
            }
        }
    }

    /// Keeps the table above complete: a write elsewhere would not show up in [`CardSource`].
    #[test]
    #[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
    fn only_this_file_writes_the_active_provider() {
        fn count_writes(folder: &std::path::Path, writes: &mut Vec<(String, usize)>) {
            for entry in std::fs::read_dir(folder).expect("source folder") {
                let path = entry.expect("source file").path();
                // `tests.rs` and the files below `tests/` hold no code of the app.
                if path.file_stem().is_some_and(|stem| stem == "tests") {
                    continue;
                }
                if path.is_dir() {
                    count_writes(&path, writes);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let source = std::fs::read_to_string(&path).expect("source");
                    let source = source.replace("\r\n", "\n");
                    let code = source
                        .split("#[cfg(test)]\nmod ")
                        .next()
                        .unwrap_or_default();
                    let count = code.matches("active_provider_id = ").count();
                    if count > 0 {
                        let name = path.file_name().expect("name").to_string_lossy();
                        writes.push((name.into_owned(), count));
                    }
                }
            }
        }
        let mut writes = Vec::new();
        let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        count_writes(&sources, &mut writes);
        // The reset to `UNRESOLVED` before another preset takes over, and `put_back_card`.
        // `fill_in_card` replaces the ID in place.
        assert_eq!(writes, [("provider_routing.rs".to_owned(), 2)]);
    }

    /// The edit moves the default at once, so a later removal of the old provider changes nothing.
    #[test]
    fn preset_moved_to_another_provider_takes_the_default_with_it() {
        let (hosted, local) = hosted_and_local_openai();
        let on_local = AssistantPreset {
            id: shale_core::PresetId::new(),
            ..preset_saved_on(&local)
        };
        let on_hosted = AssistantPreset {
            default_instance: Some(PresetInstance::of(&hosted)),
            ..on_local.clone()
        };
        for picked_by_hand in [false, true] {
            let mut state = state_with(&[&hosted, &local]);
            state.presets = vec![on_local.clone()];
            state.apply_preset(&on_local);
            if picked_by_hand {
                select(&mut state, &local, "qwen");
            }
            update_preset(&mut state, &on_hosted);
            // A model picked by hand stays where it is.
            let expected = if picked_by_hand { local.id } else { hosted.id };
            assert_eq!(state.active_request_provider_id(), Ok(Some(expected)));
            load_providers(&mut state, &[&hosted]);
            if picked_by_hand {
                assert_nothing_is_sent(&state);
            } else {
                assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));
            }
        }
    }

    /// Providers have not arrived, everything else has.
    fn loading_window(active: &ProviderConfig, presets: &[&AssistantPreset]) -> ShaleUiState {
        let mut state = ShaleUiState::default();
        let _ = state.apply_core_event(preferences_on(active, "qwen"));
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: presets.iter().map(|p| (*p).clone()).collect(),
            active_preset_id: None,
        });
        state
    }

    fn preferences_on(active: &ProviderConfig, model: &str) -> CoreEvent {
        CoreEvent::PreferencesLoaded {
            preferences: AppPreferences {
                active_provider: active.kind,
                active_provider_id: Some(active.id),
                active_provider_id_is_exact: true,
                active_model_id: model.into(),
                ..AppPreferences::default()
            },
        }
    }

    fn providers_event(providers: &[&ProviderConfig]) -> CoreEvent {
        CoreEvent::ProvidersUpdated {
            providers: providers.iter().map(|c| (*c).clone()).collect(),
            configured_keys: Vec::new(),
            configured_provider_ids: Vec::new(),
            session_only_provider_ids: Vec::new(),
        }
    }

    fn shipped_openai_preset() -> AssistantPreset {
        builtin_presets()
            .into_iter()
            .find(|p| p.default_provider == Some(ProviderKind::OpenAi))
            .expect("shipped OpenAI preset")
    }

    #[test]
    fn nothing_can_be_chosen_or_sent_until_everything_has_arrived() {
        let (hosted, local) = hosted_and_local_openai();
        let shipped = shipped_openai_preset();
        let events = [
            preferences_on(&local, "qwen"),
            CoreEvent::PresetsUpdated {
                presets: vec![shipped.clone()],
                active_preset_id: None,
            },
            providers_event(&[&hosted, &local]),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut state = ShaleUiState::default();
            for index in order {
                let chat = state.to_preferences();
                let quick_ask = state.quick_ask.clone();
                let arena = state.arena_slots.clone();
                state.apply_preset(&shipped);
                assert_eq!(state.select_preset_slot(1), None);
                select(&mut state, &hosted, "gpt");
                state.cycle_model();
                state.select_quick_ask_model(Some(hosted.id), hosted.kind, "gpt");
                assert!(!state.set_arena_slot_model(0, Some(hosted.id), hosted.kind, "gpt"));
                assert!(!state.add_arena_slot());
                assert!(!state.remove_arena_slot(0));
                assert_eq!(state.to_preferences(), chat);
                assert_eq!(state.quick_ask.model_id, quick_ask.model_id);
                assert!(!state.quick_ask.custom_model_selected);
                assert_eq!(state.arena_slots, arena);
                for message in [
                    state.undecided_provider_message(state.active_provider_id),
                    state.undecided_quick_ask_message(),
                ] {
                    assert!(message.is_some_and(|m| m.contains("still loading")));
                }
                let refused = Err(ProviderChoiceError::StillLoading);
                assert_eq!(state.active_request_provider_id(), refused);
                let _ = state.apply_core_event(events[index].clone());
            }
            // Nothing is applied afterwards, and the same choice works now.
            assert_eq!(state.active_preset_id, None, "{order:?}");
            assert_eq!(state.active_model_id, "qwen");
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
            state.apply_preset(&shipped);
            assert_eq!(state.active_preset_id, Some(shipped.id));
            assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
        }
    }

    #[test]
    fn unreadable_data_is_named_instead_of_asking_to_wait() {
        let (hosted, local) = hosted_and_local_openai();
        let mut state = loading_window(&local, &[]);
        let _ = state.apply_core_event(CoreEvent::StoredDataUnreadable {
            data: StoredData::Providers,
            reason: "disk I/O error".into(),
        });
        for message in [
            state.loading_message(NOTHING_CHANGED),
            state.undecided_provider_message(state.active_provider_id),
            state.undecided_quick_ask_message(),
        ] {
            let message = message.expect("refused");
            assert!(message.contains("could not read your providers: disk I/O error."));
            assert!(message.contains("open it again"), "{message}");
            assert!(!message.contains("in a moment"), "{message}");
        }
        // A later attempt can succeed.
        load_providers(&mut state, &[&hosted, &local]);
        assert_eq!(state.loading_message(NOTHING_CHANGED), None);
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
    }

    #[test]
    fn preset_applied_in_another_window_is_not_asked_about_again() {
        let hosted = provider(ProviderKind::Ollama, "https://ollama.example.com");
        let local = ProviderConfig::for_kind(ProviderKind::Ollama);
        let private = local_private();
        let on_hosted = AssistantPreset {
            id: PresetId::new(),
            default_instance: Some(PresetInstance::of(&hosted)),
            ..private.clone()
        };
        let model = private.default_model.clone().expect("model");
        let mut state = state_with(&[&hosted, &local]);
        state.presets = vec![private.clone(), on_hosted.clone()];
        state.apply_preset(&private);
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));

        // The preferences of the other window arrive before its preset. Until then the hosted
        // address stays refused under "Local Private".
        let _ = state.apply_core_event(preferences_on(&hosted, &model));
        assert_ne!(state.active_request_provider_id(), Ok(Some(hosted.id)));
        let _ = state.apply_core_event(CoreEvent::PresetsUpdated {
            presets: vec![private, on_hosted.clone()],
            active_preset_id: Some(on_hosted.id),
        });
        assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));
    }

    #[test]
    fn answer_in_the_preset_counts_only_once_it_is_saved() {
        let (hosted, local) = hosted_and_local_openai();
        let stored = AssistantPreset {
            id: PresetId::new(),
            ..preset_saved_on(&local)
        };
        let edited = AssistantPreset {
            default_instance: Some(PresetInstance::of(&hosted)),
            ..stored.clone()
        };
        // What the editor does when the user saves.
        let edit = |state: &mut ShaleUiState| {
            state.note_edited_preset(&edited);
            state.presets = vec![edited.clone()];
        };
        let mut state = state_with(&[&hosted, &local]);
        state.preferences_hydrated = true;
        state.presets = vec![stored.clone()];
        state.apply_preset(&stored);
        edit(&mut state);
        // The local server is removed before the engine has answered.
        load_providers(&mut state, &[&hosted]);
        assert_nothing_is_sent(&state);
        // The save failed, so the engine sends the preset from before the edit.
        update_preset(&mut state, &stored);
        assert_nothing_is_sent(&state);
        load_providers(&mut state, &[&hosted]);
        assert_nothing_is_sent(&state);

        // The same answer again, and this time it is saved.
        edit(&mut state);
        assert_nothing_is_sent(&state);
        assert!(update_preset(&mut state, &edited));
        assert_eq!(state.active_request_provider_id(), Ok(Some(hosted.id)));
    }
}
