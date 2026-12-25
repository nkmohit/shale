//! Preset, model, and parameter selection scoped to the open conversation.
//!
//! `ShaleUiState::active_*` and `model_params` always describe what the next message
//! will use. Opening a conversation loads its own selection into them and parks the
//! workspace default (what new chats start with) in `workspace_selection`, so
//! browsing old chats never changes the default and vice versa.

use shale_core::{
    AppCommand, ArenaColumn, AssistantPreset, Conversation, ConversationId, ConversationTree,
    EndpointClass, LOCAL_PRIVATE_PRESET_ID, ModelBinding, ModelParams, PresetId, ProviderId,
    ProviderKind,
};

use crate::fallback::StandIn;
use crate::state::{ShaleUiState, short_preset_label};

/// What wrote an answer outside of a chat (Quick Ask or Arena). A chat made from the answer
/// continues with exactly this, whatever was selected in the meantime.
#[derive(Debug, Clone, PartialEq)]
pub struct AnswerSource {
    pub preset_id: Option<PresetId>,
    pub model: ModelBinding,
    pub params: ModelParams,
}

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
    /// See [`shale_core::AppPreferences::active_provider_id_is_exact`].
    pub(crate) provider_id_is_exact: bool,
    /// See [`shale_core::AppPreferences::active_model_was_picked`].
    pub(crate) model_was_picked: bool,
    /// See [`ShaleUiState::provider_id_before_repair`].
    pub(crate) provider_id_before_repair: Option<Option<ProviderId>>,
}

impl ChatSelection {
    pub(crate) fn binding(&self) -> ModelBinding {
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

fn names_a_card(provider_id: Option<ProviderId>) -> bool {
    provider_id.is_some_and(|id| id != ProviderId::UNRESOLVED)
}

pub(crate) fn names_a_model(preset: &AssistantPreset) -> bool {
    preset.default_provider.is_some() || preset.default_model.is_some()
}

fn preset_allows_model(preset: &AssistantPreset, provider: ProviderKind, model_id: &str) -> bool {
    preset.default_provider.is_none_or(|p| p == provider)
        && preset
            .default_model
            .as_deref()
            .is_none_or(|m| m == model_id)
}

/// Whether a request with these values uses everything that `preset` decides. What the preset
/// leaves open does not count.
fn is_preset_in_force(
    preset: &AssistantPreset,
    provider: ProviderKind,
    model_id: &str,
    params: &ModelParams,
) -> bool {
    fn is_kept<T: PartialEq>(wanted: Option<T>, actual: Option<T>) -> bool {
        wanted.is_none() || wanted == actual
    }
    let wanted = preset.applied_params();
    let prompt = |params: &ModelParams| {
        let prompt = params.system_prompt.as_deref().unwrap_or_default().trim();
        (!prompt.is_empty()).then(|| prompt.to_owned())
    };
    preset_allows_model(preset, provider, model_id)
        && (params.local_only || !wanted.local_only)
        && is_kept(prompt(&wanted), prompt(params))
        && is_kept(wanted.temperature, params.temperature)
        && is_kept(wanted.top_p, params.top_p)
        && is_kept(wanted.max_tokens, params.max_tokens)
        && is_kept(wanted.reasoning_effort, params.reasoning_effort)
        && wanted.tools_enabled == params.tools_enabled
}

impl ShaleUiState {
    pub(crate) fn active_binding(&self) -> ModelBinding {
        self.active_selection().binding()
    }

    pub(crate) fn active_selection(&self) -> ChatSelection {
        ChatSelection {
            preset_id: self.active_preset_id,
            provider_id: self.active_provider_id,
            scanned_url: self.active_scanned_url.clone(),
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
            model_chosen: self.active_model_chosen,
            endpoint: self.active_endpoint,
            params: self.model_params.clone(),
            provider_id_is_exact: self.active_provider_id_is_exact,
            model_was_picked: self.active_model_was_picked,
            provider_id_before_repair: self.provider_id_before_repair,
        }
    }

    fn set_active_selection(&mut self, selection: ChatSelection) {
        self.put_selection(selection);
        self.system_prompt_edited = false;
        self.sync_quick_ask_model();
    }

    pub(crate) fn put_selection(&mut self, selection: ChatSelection) {
        self.active_preset_id = selection.preset_id;
        self.put_back_card(
            selection.provider_id,
            selection.provider_id_is_exact,
            selection.model_was_picked,
            selection.provider_id_before_repair,
        );
        self.active_scanned_url = selection.scanned_url;
        self.active_provider = selection.provider;
        self.active_model_id = selection.model_id;
        self.active_model_chosen = selection.model_chosen;
        self.active_endpoint = selection.endpoint;
        self.model_params = selection.params;
    }

    /// Runs `change` on the default for new chats. While a chat is open, that is parked, and the
    /// selection of the chat stays as it is.
    pub(crate) fn with_default_selection<R>(&mut self, change: impl FnOnce(&mut Self) -> R) -> R {
        let Some(workspace) = self.workspace_selection.take() else {
            return change(self);
        };
        let shown = self.active_selection();
        let picked_in_quick_ask = self.quick_ask.custom_model_selected;
        self.put_selection(workspace);
        let result = change(self);
        self.workspace_selection = Some(self.active_selection());
        self.put_selection(shown);
        self.quick_ask.custom_model_selected = picked_in_quick_ask;
        result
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

    /// Lets an empty chat that this window just created start with what the window shows. The next
    /// bind saves that, so a later change of the default does not reach the chat. A chat created
    /// for a message has its model from the start.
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
        // The preset from its folder decides, not what the window shows.
        if !is_new || self.is_folder_preset_chat() {
            return;
        }
        if created_here && self.preferences_hydrated {
            if let Some(shown) = self.workspace_selection.clone() {
                self.set_active_selection(shown);
            }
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
        let preset = conversation.preset_id.and_then(|id| self.preset(id));
        // The ID stays even if the preset was deleted: the engine keeps the MCP servers of the chat
        // limited by it, and that of "Local Private" can be the only record that the chat must stay
        // local.
        let preset_id = conversation.preset_id;
        let is_local_preset = preset.map_or(
            preset_id == Some(LOCAL_PRIVATE_PRESET_ID),
            AssistantPreset::stays_local,
        );

        // A preset from the folder decides on the model, not the last answer, which can be from
        // before the chat was moved.
        let has_folder_preset = conversation.preset_over_workspace().is_some();
        let bound = match &conversation.model_binding {
            None if has_folder_preset => None,
            _ => tree.bound_model(),
        };
        let Some(mut binding) = bound else {
            // Nothing says which model the chat used. Its preset decides, and only what that
            // leaves open comes from the default.
            let without_preset = ChatSelection {
                preset_id,
                model_chosen: false,
                params: ModelParams {
                    local_only: is_local_preset,
                    ..ModelParams::default()
                },
                ..workspace.clone()
            };
            let mut selection = match preset {
                Some(preset) => self.with_preset(without_preset, preset),
                None => without_preset,
            };
            if let Some(params) = &conversation.model_params {
                selection.params.clone_from(params);
            }
            self.keep_local_until_chosen(tree, &mut selection);
            return selection;
        };
        self.resolve_bound_provider(&mut binding);
        let endpoint = binding
            .endpoint
            .or_else(|| binding.current_endpoint(&self.providers));
        // The snapshot stays valid even when its preset has since been edited or deleted. Older
        // and imported chats have none. They never borrow the prompt of the default.
        let params = conversation.model_params.clone().unwrap_or_else(|| {
            let mut params =
                preset.map_or_else(ModelParams::default, AssistantPreset::applied_params);
            // An older chat may have moved on to another model than that of "Local Private".
            params.local_only = is_local_preset
                && endpoint != Some(EndpointClass::Hosted)
                && preset
                    .is_none_or(|p| preset_allows_model(p, binding.provider, &binding.model_id));
            params
        });
        ChatSelection {
            preset_id,
            provider_id: binding.provider_id,
            scanned_url: binding.scanned_url,
            provider: binding.provider,
            model_id: binding.model_id,
            model_chosen: binding.chosen_by_user,
            endpoint,
            params,
            provider_id_is_exact: true,
            // The chat has its own model, whatever its preset says by now.
            model_was_picked: names_a_card(binding.provider_id),
            provider_id_before_repair: None,
        }
    }

    pub(crate) fn preset(&self, id: PresetId) -> Option<&AssistantPreset> {
        self.presets.iter().find(|p| p.id == id)
    }

    /// Returns `base` with everything that `preset` decides.
    pub(crate) fn with_preset(
        &self,
        base: ChatSelection,
        preset: &AssistantPreset,
    ) -> ChatSelection {
        let mut selection = base;
        selection.preset_id = Some(preset.id);
        selection.params = preset.applied_params();
        if !names_a_model(preset) {
            return selection;
        }
        selection.scanned_url = None;
        if let Some(provider) = preset.default_provider {
            selection.provider_id =
                Some(self.instance_for_preset_after(preset, provider, selection.provider_id));
            selection.provider_id_is_exact = true;
            selection.model_was_picked = false;
            selection.provider_id_before_repair = None;
            selection.provider = provider;
        }
        if let Some(model) = &preset.default_model {
            selection.model_id.clone_from(model);
        }
        selection.endpoint = selection.binding().current_endpoint(&self.providers);
        selection
    }

    /// Whether everything that the active preset decides applies to the next message.
    #[must_use]
    pub fn is_active_preset_in_force(&self) -> bool {
        self.active_preset().is_some_and(|preset| {
            is_preset_in_force(
                preset,
                self.active_provider,
                &self.active_model_id,
                &self.model_params,
            )
        })
    }

    /// Whether lists of presets mark `id` as the active one.
    pub(crate) fn is_preset_active(&self, id: PresetId) -> bool {
        self.active_preset_id == Some(id) && self.is_active_preset_in_force()
    }

    /// Returns the active preset if its name may be shown. "Local Private" may only be named
    /// while the engine refuses hosted endpoints for this chat.
    pub(crate) fn nameable_preset(&self) -> Option<&AssistantPreset> {
        self.active_preset()
            .filter(|p| !p.stays_local() || self.model_params.local_only)
    }

    /// Returns the preset label of the composer.
    #[must_use]
    pub fn active_preset_label(&self) -> String {
        match (self.nameable_preset(), self.active_preset()) {
            (Some(preset), _) => {
                let name = short_preset_label(&preset.name);
                if self.is_active_preset_in_force() {
                    name
                } else {
                    format!("{name} (changed)")
                }
            }
            (None, Some(_)) => "Changed preset".into(),
            // The preset was deleted, but its promise still holds.
            (None, None) if self.model_params.local_only => "Local only".into(),
            (None, None) => "No preset".into(),
        }
    }

    /// Marks a default from an older version, which has "Local Private" and its model but not
    /// yet [`ModelParams::local_only`].
    pub(crate) fn adopt_local_promise_of_default(&mut self) {
        if !self.preferences_hydrated || !self.providers_loaded {
            return;
        }
        let default = self.default_selection();
        let keeps_promise = default
            .preset_id
            .and_then(|id| self.preset(id))
            .is_some_and(|p| {
                p.stays_local() && preset_allows_model(p, default.provider, &default.model_id)
            })
            && default.binding().current_endpoint(&self.providers) != Some(EndpointClass::Hosted);
        if keeps_promise && !default.params.local_only {
            self.local_promise_was_adopted = true;
            match &mut self.workspace_selection {
                Some(workspace) => workspace.params.local_only = true,
                None => self.model_params.local_only = true,
            }
        }
    }

    /// Whether Quick Ask uses the model of the chat, and not one picked in Quick Ask.
    pub(crate) fn quick_ask_uses_chat_model(&self) -> bool {
        let chat = self.selection_outside_chats();
        chat.provider == self.quick_ask.provider && chat.model_id == self.quick_ask.model_id
    }

    /// Returns what answers a Quick Ask question that is sent to the card `provider_id` now.
    pub(crate) fn quick_ask_source(&self, provider_id: Option<ProviderId>) -> AnswerSource {
        let chat = self.selection_outside_chats();
        let mut params = self.inherited_arena_params();
        if params.local_only && !self.quick_ask_uses_chat_model() {
            // The model was picked for Quick Ask and may be hosted. The prompt belongs to a chat
            // that must stay local.
            params.local_only = false;
            params.system_prompt = None;
        }
        AnswerSource {
            preset_id: chat.preset_id,
            model: ModelBinding {
                provider_id,
                provider: self.quick_ask.provider,
                model_id: self.quick_ask.model_id.clone(),
                endpoint: None,
                scanned_url: None,
                chosen_by_user: self.quick_ask.custom_model_selected,
            },
            params,
        }
    }

    /// Returns what wrote the answer in an Arena column. A column runs with its own parameters,
    /// so it has a preset only if these are the ones of the active preset.
    pub(crate) fn arena_answer_source(&self, column: &ArenaColumn) -> AnswerSource {
        let preset = self.active_preset().filter(|p| {
            is_preset_in_force(p, column.provider_kind, &column.model_id, &column.params)
        });
        AnswerSource {
            preset_id: preset.map(|p| p.id),
            model: ModelBinding {
                provider_id: column.provider_id,
                provider: column.provider_kind,
                model_id: column.model_id.clone(),
                endpoint: None,
                scanned_url: None,
                chosen_by_user: true,
            },
            params: column.params.clone(),
        }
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

    /// Records a model that the user picked by hand.
    ///
    /// The preset stays only as a changed one. "Local Private" ends, unless the pick is its own
    /// model on a local card. The pick also becomes the default for new chats, but never at the
    /// expense of the default preset: a preset that decides on a model keeps it. A pick in a chat
    /// with a preset from its folder stays in that chat.
    pub(crate) fn commit_model_choice(&mut self) {
        self.selection_follows_conversation = false;
        self.composer_draft_model = None;
        self.pending_text_only_images_confirm = false;
        self.clear_over_context_confirm();
        self.active_model_chosen = true;
        self.local_promise_was_adopted = false;
        self.active_endpoint = self
            .active_selection()
            .binding()
            .current_endpoint(&self.providers);
        let is_local = self.active_endpoint == Some(EndpointClass::Local);
        self.model_params.local_only = is_local
            && self.active_preset().is_some_and(|p| {
                p.stays_local()
                    && preset_allows_model(p, self.active_provider, &self.active_model_id)
            });
        let breaks_default_preset = self.workspace_selection.as_ref().is_some_and(|workspace| {
            let is_preset_kept = |provider, model_id: &str| {
                workspace
                    .preset_id
                    .and_then(|id| self.preset(id))
                    .is_some_and(|p| is_preset_in_force(p, provider, model_id, &workspace.params))
            };
            (workspace.params.local_only && !is_local)
                || (is_preset_kept(workspace.provider, &workspace.model_id)
                    && !is_preset_kept(self.active_provider, &self.active_model_id))
        });
        if !breaks_default_preset && !self.is_folder_preset_chat() {
            self.copy_model_to_default();
        }
    }

    /// Makes the active model the default for new chats, by the choice of the user.
    fn copy_model_to_default(&mut self) {
        self.default_stand_in = StandIn::No;
        self.note_default_was_chosen();
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.provider_id = self.active_provider_id;
            workspace.scanned_url.clone_from(&self.active_scanned_url);
            workspace.provider = self.active_provider;
            workspace.model_id.clone_from(&self.active_model_id);
            workspace.endpoint = self.active_endpoint;
            workspace.provider_id_is_exact = self.active_provider_id_is_exact;
            workspace.model_was_picked = self.active_model_was_picked;
            workspace.provider_id_before_repair = self.provider_id_before_repair;
        }
    }

    /// Applies an [`AssistantPreset`]'s model and parameters to active UI state. Changes nothing
    /// until everything is loaded.
    pub fn apply_preset(&mut self, preset: &AssistantPreset) {
        if !self.is_everything_loaded() {
            return;
        }
        self.composer_draft_model = None;
        self.pending_text_only_images_confirm = false;
        self.clear_over_context_confirm();
        self.local_promise_was_adopted = false;
        if let Some(provider) = preset.default_provider {
            // A model picked in Quick Ask before the switch may be hosted, so it must not
            // outlive a switch to a preset that names a provider.
            self.quick_ask.custom_model_selected = false;
            self.set_provider_of_applied_preset(preset, provider);
        }
        let mut selection = self.with_preset(self.active_selection(), preset);
        // A preset without a model keeps this chat's model, which must not become the
        // default for new chats.
        let names_a_model = names_a_model(preset);
        selection.model_chosen |= names_a_model;
        self.set_active_selection(selection);
        self.selection_follows_conversation = false;
        self.forget_unsaved_param_edits();
        self.note_default_was_chosen();
        if let Some(workspace) = &mut self.workspace_selection {
            workspace.preset_id = self.active_preset_id;
            workspace.params = self.model_params.clone();
        }
        if names_a_model {
            self.copy_model_to_default();
        }
    }

    /// Applies `preset` on top of `base` to the open chat, and not to the default.
    pub(crate) fn apply_preset_to_this_chat(
        &mut self,
        base: ChatSelection,
        preset: &AssistantPreset,
    ) {
        if !self.is_everything_loaded() {
            return;
        }
        if preset.default_provider.is_some() {
            self.quick_ask.custom_model_selected = false;
        }
        let mut selection = self.with_preset(base, preset);
        selection.model_chosen |= names_a_model(preset);
        self.use_selection_in_this_chat(selection);
    }

    /// Lets the open chat go on with `selection`, which does not become the default.
    pub(crate) fn use_selection_in_this_chat(&mut self, mut selection: ChatSelection) {
        self.composer_draft_model = None;
        self.pending_text_only_images_confirm = false;
        self.clear_over_context_confirm();
        self.folder_ui.choosing_preset = None;
        if let Some(tree) = &self.active_tree {
            self.keep_local_until_chosen(tree, &mut selection);
        }
        self.workspace_selection = Some(self.default_selection());
        self.set_active_selection(selection);
        self.selection_follows_conversation = false;
    }

    /// Marks `selection` as local if `tree` ran locally, the card is hosted and the user has not
    /// picked the model. The chat then asks before it is sent there. The engine does the same.
    fn keep_local_until_chosen(&self, tree: &ConversationTree, selection: &mut ChatSelection) {
        let card = self
            .providers
            .iter()
            .find(|card| Some(card.id) == selection.provider_id);
        if !selection.model_chosen
            && let Some(bound) = tree.bound_model()
            && card.is_some_and(|card| !bound.may_continue_on(card))
        {
            selection.endpoint = Some(EndpointClass::Local);
        }
    }

    /// Records an explicit sampling change (temperature, top-p, max tokens, reasoning
    /// effort) for this chat and for new chats. In a chat with a preset from its folder, only
    /// for this chat.
    pub(crate) fn commit_sampling_choice(&mut self) {
        self.selection_follows_conversation = false;
        if self.workspace_selection.is_none() || !self.is_folder_preset_chat() {
            self.note_default_was_chosen();
        }
        if !self.is_folder_preset_chat()
            && let Some(workspace) = &mut self.workspace_selection
        {
            workspace.params = ModelParams {
                system_prompt: workspace.params.system_prompt.take(),
                local_only: workspace.params.local_only,
                ..self.model_params.clone()
            };
        }
    }

    /// Returns the text for the system prompt editor.
    pub(crate) fn editable_system_prompt(&self) -> String {
        self.model_params
            .system_prompt
            .clone()
            .or_else(|| {
                // A chat has its own prompt, also if that is empty. Filling in the preset's
                // current one here would write it into the chat.
                let is_chat_open = self.active_tree.is_some();
                let preset = self.active_preset().filter(|_| !is_chat_open)?;
                Some(preset.system_prompt.clone())
            })
            .unwrap_or_default()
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

    /// Like [`Self::bind_active_conversation`], after a turn with a model for one message only. The
    /// engine records the model of every turn on the chat, but this chat goes on with its own.
    pub(crate) fn rebind_after_one_off_turn(&mut self) -> Option<AppCommand> {
        let conversation = self.active_tree.as_mut()?.conversation_mut();
        conversation.model_binding = None;
        self.bind_active_conversation()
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

    /// Like [`Self::bind_edited_conversation`], for a chat that is about to send. A preset that
    /// this window no longer shows, such as a deleted one, must not stay on the chat.
    pub(crate) fn bind_conversation_for_turn(&mut self) -> Option<AppCommand> {
        let stored = self.active_tree.as_ref()?.conversation().preset_id;
        // Without a parked default, no chat has loaded its selection yet.
        if stored == self.active_preset_id || self.workspace_selection.is_none() {
            self.bind_edited_conversation()
        } else {
            self.bind_active_conversation()
        }
    }

    /// Stops waiting for a choice of this window that could not be saved, so that changes from
    /// other windows count again. The next message still uses the choice.
    pub(crate) fn forget_unsaved_selection(
        &mut self,
        conversation_id: ConversationId,
        preset_id: Option<PresetId>,
        model: &ModelBinding,
        params: &ModelParams,
    ) {
        self.unconfirmed_selection.take_if(|(id, selection)| {
            *id == conversation_id
                && selection.preset_id == preset_id
                && selection.params == *params
                && selection.binding() == *model
        });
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
            default_instance: None,
            default_model: None,
            default_params: ModelParams::default(),
            enabled_mcp_servers: Vec::new(),
            fallback: Vec::new(),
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
        conversation.model_params = Some(preset.applied_params());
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
            session_only_provider_ids: Vec::new(),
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
        let mut state = ShaleUiState::loaded();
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
        let mut state = ShaleUiState::loaded();
        open(&mut state, &tree);

        let preferences = shale_core::AppPreferences {
            active_provider: ProviderKind::OpenAi,
            active_model_id: "cloud-default".into(),
            model_params: writer.applied_params(),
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
        let mut state = ShaleUiState::loaded();
        state.presets = vec![writer.clone()];
        state.apply_preset(&writer);

        open(
            &mut state,
            &bound_chat(&gone, model(ProviderKind::Ollama, "local-model")),
        );
        // The ID stays, because the chat must not get more tool servers than its preset had.
        assert_eq!(state.active_preset_id, Some(gone.id));
        assert_eq!(state.active_preset(), None);
        assert_eq!(prompt(&state), Some("You are Gone."));
        assert_eq!(state.active_provider, ProviderKind::Ollama);

        let mut unbound = unbound_chat(ProviderKind::Ollama, "local-model");
        unbound.conversation_mut().preset_id = Some(gone.id);
        open(&mut state, &unbound);
        assert_eq!(state.active_preset_id, Some(gone.id));
        assert_eq!(prompt(&state), None);
    }

    #[test]
    fn a_chat_keeps_its_card_after_it_was_removed() {
        for kind in [ProviderKind::OpenAiCompatible, ProviderKind::Anthropic] {
            let mut local = endpoint("Mine", "http://127.0.0.1:8000/v1");
            local.kind = kind;
            let mut cloud = endpoint("Hosted", "https://api.example.com/v1");
            cloud.kind = kind;
            let mut state = ShaleUiState::loaded();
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

        let mut state = ShaleUiState::loaded();
        load_providers(&mut state, &[&local]);
        open(&mut state, &old);
        assert_eq!(state.active_request_provider_id(), Ok(Some(local.id)));
        assert!(state.bind_edited_conversation().is_none());

        // The default for new chats uses the hosted card with the same model name. That says
        // nothing about this chat.
        for cards in [vec![&cloud], vec![&local, &cloud], vec![&cloud, &local]] {
            let mut state = ShaleUiState::loaded();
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
        let mut state = ShaleUiState::loaded();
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
        let mut state = ShaleUiState::loaded();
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
        let mut state = ShaleUiState::loaded();
        state.presets = vec![shared.clone()];
        state.preferences_hydrated = true;
        load_providers(&mut state, &[]);
        state.select_model(ProviderKind::Ollama, "local-default");
        state.apply_preset(&shared);
        state.restore_workspace_selection();
        let request_id = state.begin_create_conversation();
        let mut tree = ConversationTree::new(Conversation::new("New"));
        tree.conversation_mut().preset_id = Some(shared.id);
        state.apply_core_event(CoreEvent::ConversationCreated {
            request_id: Some(request_id),
            tree: Box::new(tree),
        });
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
        let mut windows = [ShaleUiState::loaded(), ShaleUiState::loaded()];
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
        let mut state = ShaleUiState::loaded();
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
        let mut state = ShaleUiState::loaded();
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

    fn local_private() -> AssistantPreset {
        shale_core::builtin_presets()
            .into_iter()
            .find(|p| p.id == LOCAL_PRIVATE_PRESET_ID)
            .expect("Local Private")
    }

    /// State with the default cards, presets and "Local Private" as the default for new chats.
    fn state_with_local_private_default() -> ShaleUiState {
        let mut state = ShaleUiState::loaded();
        let cards = ProviderConfig::default_configs();
        load_providers(&mut state, &cards.iter().collect::<Vec<_>>());
        state.preferences_hydrated = true;
        state.apply_preset(&local_private());
        assert_eq!(state.active_preset_label(), "Local Private");
        state
    }

    fn move_ollama_to(state: &mut ShaleUiState, base_url: &str) {
        let mut cards = state.providers.clone();
        for card in cards.iter_mut().filter(|c| c.kind == ProviderKind::Ollama) {
            card.base_url = base_url.into();
        }
        load_providers(state, &cards.iter().collect::<Vec<_>>());
    }

    #[test]
    fn an_imported_chat_has_no_preset_and_keeps_the_model_that_answered() {
        let mut state = state_with_local_private_default();
        open(&mut state, &unbound_chat(ProviderKind::OpenAi, "gpt-old"));
        assert_eq!(state.active_preset_id, None);
        assert_eq!(state.active_preset_label(), "No preset");
        assert_eq!(prompt(&state), None);
        assert_eq!(state.active_model_id, "gpt-old");
        assert!(!state.model_params.local_only);
        assert!(!is_refused(&state));
        assert!(state.bind_edited_conversation().is_none());

        // The default is untouched.
        state.restore_workspace_selection();
        assert_eq!(state.active_preset_label(), "Local Private");
        assert!(state.model_params.local_only);
    }

    /// An import and a sync keep only the promise of a chat, not its model or preset.
    #[test]
    fn a_chat_that_only_knows_that_it_stays_local_is_not_sent_to_a_hosted_default() {
        let mut state = state_with_local_private_default();
        state.select_model(ProviderKind::OpenAi, "hosted-default");
        let answered = unbound_chat(ProviderKind::OpenAi, "gpt-old");
        let empty = ConversationTree::new(Conversation::new("Empty"));
        for mut tree in [answered, empty] {
            tree.conversation_mut().model_params = Some(ModelParams {
                local_only: true,
                ..ModelParams::default()
            });
            open(&mut state, &tree);
            assert!(state.model_params.local_only);
            assert!(is_refused(&state));
        }
    }

    #[test]
    fn an_older_local_private_chat_without_an_answer_uses_the_model_of_the_preset() {
        let mut state = state_with_local_private_default();
        state.select_model(ProviderKind::OpenAi, "hosted-default");
        let mut old = ConversationTree::new(Conversation::new("Old"));
        old.conversation_mut().preset_id = Some(LOCAL_PRIVATE_PRESET_ID);
        open(&mut state, &old);
        assert_eq!(state.active_provider, ProviderKind::Ollama);
        assert_eq!(state.active_preset_label(), "Local Private");
        assert!(!is_refused(&state));

        move_ollama_to(&mut state, "https://ollama.example.com");
        assert!(is_refused(&state));
    }

    #[test]
    fn an_older_local_private_chat_that_a_hosted_model_answered_is_not_shown_as_private() {
        let mut state = state_with_local_private_default();
        let mut old = unbound_chat(ProviderKind::OpenAi, "gpt-old");
        old.conversation_mut().preset_id = Some(LOCAL_PRIVATE_PRESET_ID);
        open(&mut state, &old);
        assert_eq!(state.active_model_id, "gpt-old");
        assert!(!state.model_params.local_only);
        assert_eq!(state.active_preset_label(), "Changed preset");
        assert!(!state.is_preset_active(LOCAL_PRIVATE_PRESET_ID));
        assert!(!state.system_prompt_scope_label().0.contains("Private"));
    }

    #[test]
    fn a_model_picked_by_hand_ends_local_private_and_leaves_the_default_alone() {
        let mut state = state_with_local_private_default();
        let defaults = state.to_preferences();
        let private = bound_chat(
            &local_private(),
            model(
                ProviderKind::Ollama,
                local_private().default_model.as_deref().unwrap(),
            ),
        );
        open(&mut state, &private);
        assert_eq!(state.active_preset_label(), "Local Private");

        // Its own model on its own card changes nothing.
        let own_model = state.active_model_id.clone();
        state.select_model(ProviderKind::Ollama, own_model.clone());
        assert_eq!(state.active_preset_label(), "Local Private");

        state.select_model(ProviderKind::OpenAi, "gpt-picked");
        assert_eq!(state.active_preset_label(), "Changed preset");
        assert!(!is_refused(&state));
        let Some(AppCommand::SetConversationSelection { params, .. }) =
            state.bind_active_conversation()
        else {
            panic!("a pick is saved on the chat");
        };
        assert!(!params.local_only);
        // The first pick became the default too, although it changed nothing else.
        let defaults = shale_core::AppPreferences {
            active_model_was_picked: true,
            ..defaults
        };
        assert_eq!(state.to_preferences(), defaults);
        state.restore_workspace_selection();
        assert_eq!(state.active_model_id, own_model);
        assert_eq!(state.active_preset_label(), "Local Private");

        // A default preset without a model still follows the pick.
        state.active_tree = None;
        let general = preset("General");
        state.presets.push(general.clone());
        state.apply_preset(&general);
        open(&mut state, &private);
        state.select_model(ProviderKind::OpenAi, "gpt-picked");
        assert_eq!(state.to_preferences().active_model_id, "gpt-picked");
    }

    #[test]
    fn a_preset_is_shown_as_changed_once_one_of_its_values_is_not_used() {
        let mut state = ShaleUiState::loaded();
        let mut reviewer = preset("Reviewer");
        reviewer.default_provider = Some(ProviderKind::OpenAi);
        reviewer.default_model = Some("gpt".into());
        state.presets = vec![reviewer.clone()];
        state.apply_preset(&reviewer);
        assert_eq!(state.active_preset_label(), "Reviewer");
        // The preset leaves this open.
        state.model_params.max_tokens = Some(100);
        assert_eq!(state.active_preset_label(), "Reviewer");

        state.model_params.temperature = Some(0.1);
        assert_eq!(state.active_preset_label(), "Reviewer (changed)");
        state.apply_preset(&reviewer);
        state.set_system_prompt(Some("Other".into()));
        assert_eq!(state.active_preset_label(), "Reviewer (changed)");
        state.apply_preset(&reviewer);
        state.select_model(ProviderKind::OpenAi, "gpt-other");
        assert_eq!(state.active_preset_label(), "Reviewer (changed)");
    }

    #[test]
    fn local_private_edited_to_a_hosted_provider_can_send() {
        let mut state = state_with_local_private_default();
        let mut edited = local_private();
        edited.default_provider = Some(ProviderKind::OpenAi);
        edited.default_model = Some("gpt".into());
        state.presets = vec![edited.clone()];
        state.apply_preset(&edited);
        assert!(!state.model_params.local_only);
        let openai = state
            .providers
            .iter()
            .find(|c| c.kind == ProviderKind::OpenAi)
            .map(|c| c.id);
        assert!(openai.is_some());
        assert_eq!(state.active_request_provider_id(), Ok(openai));
    }

    #[test]
    fn quick_ask_with_its_own_model_does_not_send_the_prompt_of_a_private_chat() {
        let mut state = state_with_local_private_default();
        state.set_system_prompt(Some("private".into()));
        let source = state.quick_ask_source(None);
        assert!(source.params.local_only);
        assert_eq!(source.params.system_prompt.as_deref(), Some("private"));

        state.select_quick_ask_model(None, ProviderKind::OpenAi, "gpt");
        let source = state.quick_ask_source(None);
        assert!(!source.params.local_only);
        assert_eq!(source.params.system_prompt, None);

        // Without the promise, the prompt goes along as before.
        state.select_model(ProviderKind::Ollama, "picked-by-hand");
        assert!(!state.model_params.local_only);
        let source = state.quick_ask_source(None);
        assert_eq!(source.params.system_prompt.as_deref(), Some("private"));
    }

    #[test]
    fn deleting_local_private_does_not_end_its_check() {
        let bound = bound_chat(
            &local_private(),
            model(
                ProviderKind::Ollama,
                local_private().default_model.as_deref().unwrap(),
            ),
        );
        let mut older = unbound_chat(ProviderKind::Ollama, "any-model");
        older.conversation_mut().preset_id = Some(LOCAL_PRIVATE_PRESET_ID);
        for tree in [bound, older] {
            let mut state = state_with_local_private_default();
            open(&mut state, &tree);
            let presets = vec![preset("Other")];
            state.apply_core_event(CoreEvent::PresetsUpdated {
                presets,
                active_preset_id: None,
            });
            assert!(!is_refused(&state));
            assert_eq!(state.active_preset_label(), "Local only");
            move_ollama_to(&mut state, "https://ollama.example.com");
            assert!(is_refused(&state));
            // A turn does not erase what older chats know only by the ID.
            assert_eq!(state.active_preset_id, Some(LOCAL_PRIVATE_PRESET_ID));
        }
    }

    #[test]
    fn a_failed_save_does_not_make_the_window_ignore_others() {
        let shared = preset("Shared");
        let tree = bound_chat(&shared, model(ProviderKind::Ollama, "start"));
        let mut state = ShaleUiState::loaded();
        load_providers(&mut state, &[]);
        open(&mut state, &tree);
        state.select_model(ProviderKind::Ollama, "not-saved");
        let Some(AppCommand::SetConversationSelection {
            conversation_id,
            preset_id,
            model: sent,
            params,
        }) = state.bind_active_conversation()
        else {
            panic!("a pick is saved on the chat");
        };
        state.apply_core_event(CoreEvent::ConversationSelectionNotSaved {
            conversation_id,
            preset_id,
            model: Box::new(sent),
            params: Box::new(params),
        });
        assert_eq!(state.active_model_id, "not-saved");

        let mut changed = tree.conversation().clone();
        changed.model_binding = Some(model(ProviderKind::Ollama, "from-other-window"));
        state.apply_core_event(CoreEvent::ConversationUpdated {
            conversation: changed,
        });
        assert_eq!(state.active_model_id, "from-other-window");
    }

    #[test]
    fn a_default_from_an_older_version_gets_the_local_check() {
        let private = local_private();
        for (model_id, is_private) in [
            (private.default_model.as_deref().unwrap(), true),
            ("picked-later", false),
        ] {
            let mut state = ShaleUiState::loaded();
            state.apply_core_event(CoreEvent::PreferencesLoaded {
                preferences: shale_core::AppPreferences {
                    active_provider: ProviderKind::Ollama,
                    active_model_id: model_id.into(),
                    model_params: ModelParams {
                        local_only: false,
                        ..private.applied_params()
                    },
                    ..shale_core::AppPreferences::default()
                },
            });
            state.apply_core_event(CoreEvent::PresetsUpdated {
                presets: vec![private.clone()],
                active_preset_id: Some(private.id),
            });
            let cards = ProviderConfig::default_configs();
            load_providers(&mut state, &cards.iter().collect::<Vec<_>>());
            assert_eq!(state.model_params.local_only, is_private);
            assert_eq!(state.active_preset_label() == "Local Private", is_private);
        }
    }

    #[test]
    fn an_arena_answer_has_a_preset_only_if_its_column_used_it() {
        let mut state = ShaleUiState::loaded();
        let reviewer = preset("Reviewer");
        state.presets = vec![reviewer.clone()];
        state.apply_preset(&reviewer);
        let column = |params| ArenaColumn::new(ProviderKind::OpenAi, "gpt", params);
        let plain = state.arena_answer_source(&column(ModelParams::default()));
        assert_eq!(plain.preset_id, None);
        assert_eq!(plain.params, ModelParams::default());
        let same = state.arena_answer_source(&column(reviewer.applied_params()));
        assert_eq!(same.preset_id, Some(reviewer.id));
    }
}
