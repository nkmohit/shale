//! Models: the one a window uses, what it can do, and the model picker.

use std::collections::{HashMap, HashSet};

use crate::selection::ChatSelection;
use crate::theme::count_label;
use shale_core::vision::vision_support_by_name;
use shale_core::{ModelInfo, ProviderChoiceError, ProviderId, ProviderKind};

use super::ShaleUiState;
use super::types::ModelSelection;

/// Identifies which model selector opened the filterable model picker overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPickerTarget {
    /// Active Chat model (opened from the title bar or composer model pill).
    ActiveChat,
    /// Arena comparison slot/column at 0-based index.
    ArenaSlot(usize),
}

/// Selectable model entry shown in the filterable, provider-grouped model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPickerOption {
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub provider_label: String,
    pub model_id: String,
    pub display_name: String,
    pub is_configured: bool,
    pub status_label: &'static str,
    /// Whether prompts sent to this model produce images.
    pub supports_image_output: bool,
    /// Image input support, or `None` when unknown.
    pub supports_vision: Option<bool>,
}

impl ShaleUiState {
    /// Looks up the active [`ModelInfo`] from the loaded catalog.
    #[must_use]
    pub fn active_model_info(&self) -> Option<&ModelInfo> {
        self.model_info(self.active_provider, &self.active_model_id)
    }

    pub(super) fn model_info(&self, provider: ProviderKind, model_id: &str) -> Option<&ModelInfo> {
        self.models
            .iter()
            .find(|m| m.id == model_id && m.provider_kind == provider)
            .or_else(|| self.models.iter().find(|m| m.id == model_id))
    }

    /// Returns whether the model of the next message accepts images, or `None` when unknown.
    ///
    /// Mirrors the engine: only the selected provider's own answers count, from this session or
    /// an earlier one, and then the model name. `models` mixes several providers, which can serve
    /// different models under the same id, so it is used only while no provider is selected.
    #[must_use]
    pub fn active_model_vision_support(&self) -> Option<bool> {
        let model = self.composer_model();
        let model_id = model.model_id.as_str();
        let provider_id = self.request_card_id(&model);
        let known = match provider_id {
            Some(pid) => self
                .models_by_provider_id
                .get(&pid)
                .and_then(|models| models.iter().find(|m| m.id == model_id))
                .and_then(|m| m.supports_vision)
                .or_else(|| self.saved_model_vision.get(&pid)?.get(model_id).copied()),
            None if model.provider != ProviderKind::OpenAiCompatible => self
                .models
                .iter()
                .find(|m| m.id == model_id && m.provider_kind == model.provider)
                .and_then(|m| m.supports_vision),
            None => None,
        };
        known.or_else(|| vision_support_by_name(model.provider, model_id))
    }

    /// Explains why connected MCP tools are not sent with the next message, or returns `None`
    /// when they are sent or when there are none.
    #[must_use]
    pub fn unsent_mcp_tools_notice(&self) -> Option<String> {
        let count = self.connected_mcp_tool_count();
        if count == 0 {
            return None;
        }
        let tools = count_label(count as u64, "MCP tool", "MCP tools");
        let verb = if count == 1 { "is" } else { "are" };
        if !self.model_params.tools_enabled {
            return Some(format!("Tools are off; {tools} {verb} not sent"));
        }
        self.active_model_lacks_tools().then(|| {
            format!(
                "This model can't use tools; {tools} {verb} not sent. \
                 If you updated the model, refresh the provider's models in Settings."
            )
        })
    }

    /// Whether the engine leaves tools out for the selected model: its server refused them, or
    /// its listing says no. Mirrors the engine's `model_lacks_tools`.
    pub(super) fn active_model_lacks_tools(&self) -> bool {
        let model = self.composer_model();
        // A card that is gone must not be answered for by another one of its kind.
        let provider_id = self.request_card_id(&model).or(model.provider_id);
        let refused = self.tool_refusals.iter().any(|refusal| {
            refusal.model_id == model.model_id
                && provider_id.map_or(refusal.provider == model.provider, |id| {
                    refusal.provider_id == id
                })
        });
        if refused {
            return true;
        }
        let own = provider_id
            .and_then(|id| self.models_by_provider_id.get(&id))
            .and_then(|models| models.iter().find(|m| m.id == model.model_id));
        // Custom endpoints are different servers, so another one's listing says nothing.
        own.or_else(|| {
            self.models.iter().find(|m| {
                m.id == model.model_id
                    && m.provider_kind == model.provider
                    && m.provider_kind != ProviderKind::OpenAiCompatible
            })
        })
        .is_some_and(|listed| !listed.supports_tools)
    }

    /// The card that a request with `model` goes to, or `None` if that is unclear.
    pub(super) fn request_card_id(&self, model: &ModelSelection) -> Option<ProviderId> {
        // Nothing can be sent yet, so only the display depends on this.
        if !self.is_everything_loaded() {
            return model.provider_id;
        }
        self.card_for_request(
            model.provider_id,
            model.provider,
            &model.model_id,
            self.model_params.local_only,
        )
        .ok()
        .flatten()
    }

    /// Returns a compact display label for the currently selected model.
    #[must_use]
    pub fn active_model_short_name(&self) -> String {
        self.model_short_name(&self.window_model())
    }

    /// Returns a compact display label for `model`.
    pub(crate) fn model_short_name(&self, model: &ModelSelection) -> String {
        self.model_info(model.provider, &model.model_id)
            .map_or_else(
                || short_model_label(&model.model_id),
                |m| m.display_name.clone(),
            )
    }

    /// The model selected for this window.
    pub(crate) fn window_model(&self) -> ModelSelection {
        ModelSelection {
            provider_id: self.active_provider_id,
            provider: self.active_provider,
            model_id: self.active_model_id.clone(),
        }
    }

    /// The model the message in the composer is sent to: the one a restored draft was written
    /// for, else the window's.
    ///
    /// The active preset is checked on every call rather than once on restore, because another
    /// window can switch it while the draft waits.
    pub(crate) fn composer_model(&self) -> ModelSelection {
        self.composer_draft_model
            .as_ref()
            .filter(|model| !self.is_kept_local_from(model))
            .cloned()
            .unwrap_or_else(|| self.window_model())
    }

    /// Whether the chat may only be sent to this computer and `model` is hosted.
    fn is_kept_local_from(&self, model: &ModelSelection) -> bool {
        self.model_params.local_only
            && matches!(
                self.card_for_request(model.provider_id, model.provider, &model.model_id, true),
                Err(ProviderChoiceError::NotLocal(_))
            )
    }

    /// Tells the user which model a restored draft goes to when that is not obvious: it differs
    /// from the window's model, or the active preset does not allow it.
    pub(crate) fn composer_draft_model_notice(&self) -> Option<String> {
        let window_model = self.window_model();
        let draft_model = self
            .composer_draft_model
            .as_ref()
            .filter(|model| **model != window_model)?;
        let describe = |model: &ModelSelection| {
            let provider = self
                .providers
                .iter()
                .find(|config| Some(config.id) == model.provider_id)
                .map_or_else(
                    || model.provider.display_name(),
                    |config| config.display_name.as_str(),
                );
            format!("{} ({provider})", self.model_short_name(model))
        };
        let draft_label = describe(draft_model);
        let window_label = describe(&window_model);
        Some(if self.is_kept_local_from(draft_model) {
            let name = self
                .nameable_preset()
                .map_or("Local only", |preset| preset.name.as_str());
            format!("{name} is on, so this message goes to {window_label}, not to {draft_label}.")
        } else {
            format!("Only this message goes to {draft_label}. Later messages go to {window_label}.")
        })
    }

    /// Cycles to the next available model in the catalog.
    pub fn cycle_model(&mut self) {
        if self.models.is_empty() {
            return;
        }
        let idx = self
            .models
            .iter()
            .position(|m| m.id == self.active_model_id && m.provider_kind == self.active_provider)
            .unwrap_or(0);
        let next = &self.models[(idx + 1) % self.models.len()];
        let (provider, model_id) = (next.provider_kind, next.id.clone());
        self.select_model(provider, model_id);
    }

    /// Selects a specific model by provider and model ID.
    pub fn select_model(&mut self, provider: ProviderKind, model_id: impl Into<String>) {
        self.select_model_with_provider(None, provider, model_id);
    }

    /// Selects a specific model by provider instance ID, provider kind, and model ID. Changes
    /// nothing until everything is loaded, like every other choice of a model or preset.
    pub fn select_model_with_provider(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        if !self.is_everything_loaded() {
            return;
        }
        let model_id: String = model_id.into();
        let id = self.picked_provider_id(provider_id, provider, &model_id);
        self.set_picked_provider_id(id);
        self.active_scanned_url = self.scanned_url_of_pick(id, provider, &model_id);
        self.active_provider = provider;
        self.active_model_id = model_id;
        self.commit_model_choice();
        self.sync_quick_ask_model();
    }

    /// [`Self::matching_provider_id`] of the active selection.
    #[must_use]
    pub(super) fn matching_active_provider_id(&self) -> Option<ProviderId> {
        self.matching_provider_id(&self.active_selection())
    }

    /// Returns the selection's provider ID only when its configured [`ProviderKind`] matches
    /// the selected one.
    #[must_use]
    pub(super) fn matching_provider_id(&self, selection: &ChatSelection) -> Option<ProviderId> {
        let pid = selection.provider_id?;
        match self.providers.iter().find(|c| c.id == pid) {
            Some(cfg) if cfg.kind == selection.provider => Some(pid),
            Some(_) => None,
            None => Some(pid),
        }
    }

    /// Returns the configured provider instance to use for another request to the
    /// model that wrote a message. Messages record only the provider kind, so the
    /// active selection wins when it is the same model, then the one card that the model can
    /// belong to. `None` means that this is unclear.
    #[must_use]
    pub fn provider_id_for_model(&self, kind: ProviderKind, model_id: &str) -> Option<ProviderId> {
        let active = (self.active_provider == kind)
            .then(|| self.matching_active_provider_id())
            .flatten();
        if self.active_model_id == model_id && active.is_some() {
            return active;
        }
        // Models of these kinds are the same on every card. Other cards are different servers.
        let is_hosted_kind = !kind.is_local() && kind != ProviderKind::OpenAiCompatible;
        // The message does not name its card, so it must not become a named request to a hosted one.
        self.card_for_unnamed_model(kind, model_id)
            .map(|card| card.id)
            .or(active.filter(|_| is_hosted_kind))
    }

    /// Returns the first configured/reachable chat `(provider_id, provider, model_id)` in the workspace.
    #[must_use]
    pub fn first_configured_model_selection(
        &self,
    ) -> Option<(Option<ProviderId>, ProviderKind, String)> {
        if let Some(selection) = self.first_ready_selection(|_| true) {
            return Some(selection);
        }
        for &kind in &self.configured_keys {
            if let Some(model) = self
                .models
                .iter()
                .find(|m| m.provider_kind == kind && !m.supports_image_output)
            {
                let pid = self.card_for_model(kind, &model.id).map(|c| c.id);
                return Some((pid, kind, model.id.clone()));
            }
        }
        None
    }

    /// Builds the provider-grouped list of selectable models for the filterable model picker.
    ///
    /// This copies the whole catalogue. Read [`Self::model_picker_catalog`] instead, which keeps
    /// the result until its inputs change.
    ///
    /// Configured / online-local provider groups appear before unconfigured / offline ones,
    /// and all models belonging to the same provider stay contiguous under one group header.
    #[must_use]
    pub fn model_picker_options(&self) -> Vec<ModelPickerOption> {
        let mut groups: Vec<(bool, Vec<ModelPickerOption>)> = Vec::new();
        let mut group_indices: HashMap<(Option<ProviderId>, ProviderKind, String), usize> =
            HashMap::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        let mut push_option =
            |provider_id: Option<ProviderId>,
             provider: ProviderKind,
             provider_label: String,
             model_id: String,
             display_name: String,
             supports_image_output: bool,
             supports_vision: Option<bool>,
             skip_if_seen_kind: bool,
             readiness_override: Option<(bool, &'static str)>| {
                if skip_if_seen_kind && seen_kind_model.contains(&(provider, model_id.clone())) {
                    return;
                }
                let key = (provider_id, provider, model_id.clone());
                if !seen.insert(key) {
                    return;
                }
                seen_kind_model.insert((provider, model_id.clone()));
                let (is_configured, status_label) = readiness_override.unwrap_or_else(|| {
                    (
                        self.is_provider_ready(provider_id, provider),
                        self.provider_readiness_label(provider_id, provider),
                    )
                });
                let group_key = (provider_id, provider, provider_label.clone());
                let group_idx = if let Some(&idx) = group_indices.get(&group_key) {
                    idx
                } else {
                    let idx = groups.len();
                    group_indices.insert(group_key, idx);
                    groups.push((is_configured, Vec::new()));
                    idx
                };
                if let Some((_, items)) = groups.get_mut(group_idx) {
                    items.push(ModelPickerOption {
                        provider_id,
                        provider,
                        provider_label,
                        model_id,
                        display_name,
                        is_configured,
                        status_label,
                        supports_image_output,
                        supports_vision,
                    });
                }
            };

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                for model in list {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        false,
                        None,
                    );
                }
            }
            if cfg.kind.is_local()
                && let Some(runtime) = self.online_runtime_of_card(cfg)
            {
                for model in &runtime.models {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        false,
                        Some((true, "Local · Online")),
                    );
                }
            }
            if cfg.kind != ProviderKind::OpenAiCompatible {
                // Another card of this kind must not hide the built-in models of this one.
                let has_own_list = self.models_by_provider_id.contains_key(&cfg.id);
                for model in self.models.iter().filter(|m| {
                    m.provider_kind == cfg.kind && !self.is_model_of_another_server(cfg, &m.id)
                }) {
                    push_option(
                        Some(cfg.id),
                        cfg.kind,
                        cfg.display_name.clone(),
                        model.id.clone(),
                        model.display_name.clone(),
                        model.supports_image_output,
                        model.supports_vision,
                        has_own_list,
                        None,
                    );
                }
            }
        }

        for runtime in self.discovered_runtimes.iter().filter(|r| r.online) {
            let matched_cfg = self.card_of_runtime(runtime);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg
                .map_or_else(|| runtime.display_name.clone(), |c| c.display_name.clone());
            for model in &runtime.models {
                push_option(
                    provider_id,
                    runtime.kind,
                    provider_label.clone(),
                    model.id.clone(),
                    model.display_name.clone(),
                    model.supports_image_output,
                    model.supports_vision,
                    true,
                    Some((true, "Local · Online")),
                );
            }
        }

        // Only models that the cards above did not offer are left. Skip the rest before looking
        // for a card, because catalogs can hold hundreds of models.
        let listed: HashSet<(ProviderKind, &str)> = self
            .providers
            .iter()
            .filter_map(|cfg| Some((cfg.kind, self.models_by_provider_id.get(&cfg.id)?)))
            .flat_map(|(kind, list)| list.iter().map(move |m| (kind, m.id.as_str())))
            .collect();
        for model in &self.models {
            if listed.contains(&(model.provider_kind, model.id.as_str())) {
                continue;
            }
            let matched_cfg = self.card_for_model(model.provider_kind, &model.id);
            let provider_id = matched_cfg.map(|c| c.id);
            let provider_label = matched_cfg.map_or_else(
                || model.provider_kind.display_name().to_owned(),
                |c| c.display_name.clone(),
            );
            push_option(
                provider_id,
                model.provider_kind,
                provider_label,
                model.id.clone(),
                model.display_name.clone(),
                model.supports_image_output,
                model.supports_vision,
                true,
                None,
            );
        }

        let mut ready_out = Vec::new();
        let mut unready_out = Vec::new();
        for (is_ready, items) in groups {
            if is_ready {
                ready_out.extend(items);
            } else {
                unready_out.extend(items);
            }
        }
        ready_out.extend(unready_out);
        ready_out
    }

    /// Returns copies of the models matching `query`. [`Self::model_picker_matches`] copies nothing.
    #[must_use]
    pub fn filtered_model_picker_options(&self, query: &str) -> Vec<ModelPickerOption> {
        self.model_picker_matches(query).iter().cloned().collect()
    }
}

/// Formats a model count with grammatically exact singular/plural wording
/// (`"1 model"` vs `"0 models"`, `"2 models"`).
#[must_use]
pub fn format_model_count(count: usize) -> String {
    count_label(count as u64, "model", "models")
}

/// Shortens long model identifiers into compact pill labels.
#[must_use]
pub fn short_model_label(model_id: &str) -> String {
    let stripped = model_id
        .strip_prefix("anthropic/")
        .or_else(|| model_id.strip_prefix("openai/"))
        .or_else(|| model_id.strip_prefix("google/"))
        .unwrap_or(model_id);
    if stripped.chars().count() > 26 {
        let prefix: String = stripped.chars().take(23).collect();
        format!("{prefix}…")
    } else {
        stripped.to_owned()
    }
}
