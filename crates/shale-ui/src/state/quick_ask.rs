//! Quick Ask: its question, answer and model.

use std::collections::HashSet;

use crate::fallback::is_missing_key_error;
use crate::selection::AnswerSource;
use shale_core::{
    DEFAULT_MODEL_ID, MessageStatus, ModelInfo, ProviderConfig, ProviderId, ProviderKind,
    ReplyPricing, ResponseLatency, TokenUsage, WindowId,
};

use super::ShaleUiState;
use super::models::short_model_label;

/// Quick Ask request waiting for the over-budget confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickAskPaidAction {
    /// Stream the answer in place inside the Quick Ask card.
    Ask,
    /// Open a full chat that streams a fresh answer.
    OpenInChat,
}

/// Selectable model entry shown in the Quick Ask inline model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAskModelOption {
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub provider_label: String,
    pub model_id: String,
    pub display_name: String,
    pub is_configured: bool,
}

/// Ephemeral state for the Spotlight-style Quick Ask overlay or dedicated window.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickAskState {
    pub prompt: String,
    /// Prompt text that `response` / `error` / `latency` / `usage` / `response_status` belong to.
    pub answered_prompt: Option<String>,
    /// Card, model, preset and parameters that `response` was requested with.
    pub answered_by: Option<Box<AnswerSource>>,
    pub response: String,
    /// Reasoning / thinking trace streamed alongside `response`, if any.
    pub reasoning: Option<String>,
    /// Override for whether the reasoning disclosure is expanded. `None` follows the default:
    /// open while reasoning streams before any answer text, collapsed afterwards.
    pub reasoning_expanded: Option<bool>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub model_picker_open: bool,
    pub custom_model_selected: bool,
    pub is_streaming: bool,
    pub latency: Option<ResponseLatency>,
    pub usage: Option<TokenUsage>,
    /// Price of the answer, stored with it when it becomes a chat.
    pub pricing: Option<ReplyPricing>,
    pub response_status: Option<MessageStatus>,
    /// Request this window is waiting on. Unique only together with
    /// [`ShaleUiState::window_id`], because every window counts from 1.
    pub active_request_id: Option<u64>,
    /// Request the user stopped, whose last held-back text may still arrive.
    pub stopped_request_id: Option<u64>,
    pub next_request_id: u64,
    pub error: Option<String>,
    /// Request held until the user confirms spending past the monthly budget.
    pub pending_over_budget_confirm: Option<QuickAskPaidAction>,
}

impl QuickAskState {
    /// Clears the ephemeral in-place answer, reasoning, error, latency, usage, and provenance.
    pub fn clear_answer(&mut self) {
        self.answered_prompt = None;
        self.answered_by = None;
        self.response.clear();
        self.reasoning = None;
        self.reasoning_expanded = None;
        self.error = None;
        self.latency = None;
        self.usage = None;
        self.pricing = None;
        self.response_status = None;
        self.stopped_request_id = None;
    }

    /// Returns the reasoning text when it contains non-whitespace characters.
    #[must_use]
    pub fn visible_reasoning(&self) -> Option<&str> {
        self.reasoning
            .as_deref()
            .filter(|text| !text.trim().is_empty())
    }

    /// Returns whether the reasoning disclosure should render expanded right now.
    #[must_use]
    pub fn is_reasoning_expanded(&self) -> bool {
        let has_response = !self.response.trim().is_empty();
        self.reasoning_expanded
            .unwrap_or(self.is_streaming && !has_response)
    }

    /// Returns `true` when `prompt` is the question that the current answer state belongs to,
    /// however far that answer got.
    #[must_use]
    pub fn was_asked(&self, prompt: &str) -> bool {
        self.answered_prompt.as_deref().map(str::trim) == Some(prompt.trim())
    }

    /// The question whose answer (finished, partial or failed) the card shows right now. The
    /// input may already hold something else, because edits do not interrupt a running answer.
    #[must_use]
    pub fn question_on_screen(&self) -> Option<&str> {
        let shows_answer = self.is_streaming
                || !self.response.trim().is_empty()
                || self.visible_reasoning().is_some()
                || self.error.is_some()
                // A reply blocked before any text still shows its notice.
                || matches!(self.response_status, Some(MessageStatus::EndedEarly(_)));
        self.answered_prompt.as_deref().filter(|_| shows_answer)
    }

    /// Returns `true` only when the current response is a cleanly completed answer
    /// belonging to `prompt` (never streaming, cancelled, errored, or stale).
    #[must_use]
    pub fn has_promotable_answer_for(&self, prompt: &str) -> bool {
        let trimmed = prompt.trim();
        !trimmed.is_empty()
            && !self.is_streaming
            && self.error.is_none()
            && self.response_status == Some(MessageStatus::Complete)
            && !self.response.trim().is_empty()
            && self.was_asked(trimmed)
    }
}

impl Default for QuickAskState {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            answered_prompt: None,
            answered_by: None,
            response: String::new(),
            reasoning: None,
            reasoning_expanded: None,
            provider_id: None,
            provider: ProviderKind::Anthropic,
            model_id: DEFAULT_MODEL_ID.into(),
            model_picker_open: false,
            custom_model_selected: false,
            is_streaming: false,
            latency: None,
            usage: None,
            pricing: None,
            response_status: None,
            active_request_id: None,
            stopped_request_id: None,
            next_request_id: 1,
            error: None,
            pending_over_budget_confirm: None,
        }
    }
}

impl ShaleUiState {
    /// Returns `true` when a Quick Ask event answers the request this window is waiting on.
    ///
    /// Quick Ask events reach every window and request ids repeat across windows, so the
    /// window id must match too.
    pub(super) fn owns_quick_ask_request(&self, window_id: WindowId, request_id: u64) -> bool {
        window_id == self.window_id && self.quick_ask.active_request_id == Some(request_id)
    }

    /// Like [`Self::owns_quick_ask_request`], for the request that this window stopped last.
    pub(super) fn stopped_quick_ask_request(&self, window_id: WindowId, request_id: u64) -> bool {
        window_id == self.window_id && self.quick_ask.stopped_request_id == Some(request_id)
    }

    /// Returns `true` when the currently selected Quick Ask cloud provider has no API key configured.
    #[must_use]
    pub fn is_quick_ask_provider_missing_key(&self) -> bool {
        // An undecided card is reported as such when the user sends.
        !self.quick_ask.provider.is_local()
            && self.quick_ask.provider_id != Some(ProviderId::UNRESOLVED)
            && !self.is_provider_ready(self.quick_ask.provider_id, self.quick_ask.provider)
    }

    /// Clears a stale missing-key Quick Ask error once the selected provider is ready.
    fn clear_stale_quick_ask_missing_key_error(&mut self) {
        if !self.quick_ask.is_streaming
            && !self.is_quick_ask_provider_missing_key()
            && self
                .quick_ask
                .error
                .as_deref()
                .is_some_and(is_missing_key_error)
        {
            self.quick_ask.error = None;
        }
    }

    /// Returns the display label for the currently selected Quick Ask provider.
    #[must_use]
    pub fn quick_ask_provider_label(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(cfg) = self.providers.iter().find(|c| c.id == pid)
        {
            return cfg.display_name.clone();
        }
        self.quick_ask.provider.display_name().to_owned()
    }

    /// Returns a compact display label for the currently selected Quick Ask model.
    #[must_use]
    pub fn quick_ask_model_short_name(&self) -> String {
        if let Some(pid) = self.quick_ask.provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == self.quick_ask.model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == self.quick_ask.model_id && m.provider_kind == self.quick_ask.provider)
            .or_else(|| self.models.iter().find(|m| m.id == self.quick_ask.model_id))
            .map_or_else(
                || short_model_label(&self.quick_ask.model_id),
                |m| m.display_name.clone(),
            )
    }

    /// Resolves the default `(provider_id, provider, model_id)` for Quick Ask:
    /// the active model, or the first configured provider if the active model is the untouched
    /// default of a new installation and its provider is not ready.
    ///
    /// Quick Ask never replaces a chosen provider with another one, with or without a key. Without
    /// a key, it says so.
    #[must_use]
    pub fn resolve_quick_ask_default_model(&self) -> (Option<ProviderId>, ProviderKind, String) {
        let active_pid = self.matching_active_provider_id();
        if self.active_model_id.trim().is_empty() {
            return self.first_configured_model_selection().unwrap_or((
                None,
                self.active_provider,
                DEFAULT_MODEL_ID.into(),
            ));
        }
        // A provider that was chosen or may be private never gives way, see there.
        let stand_in = if self.must_keep_chat_provider() {
            None
        } else {
            self.quick_ask_stand_in()
        };
        stand_in.unwrap_or_else(|| {
            // Quick Ask shows text only, so an image model gives way to a text model of the same
            // provider, never to another provider.
            let is_text_model = |m: &&ModelInfo| {
                m.provider_kind == self.active_provider && !m.supports_image_output
            };
            let text_model = self
                .is_image_model(self.active_provider, &self.active_model_id)
                .then(|| {
                    active_pid
                        .and_then(|id| self.models_by_provider_id.get(&id))
                        .and_then(|models| models.iter().find(is_text_model))
                        .or_else(|| {
                            (self.active_provider != ProviderKind::OpenAiCompatible)
                                .then(|| self.models.iter().find(is_text_model))
                                .flatten()
                        })
                })
                .flatten()
                .map(|model| model.id.clone());
            (
                active_pid,
                self.active_provider,
                text_model.unwrap_or_else(|| self.active_model_id.clone()),
            )
        })
    }

    /// Synchronizes Quick Ask's target model to the resolved default unless the user
    /// explicitly chose a model inside Quick Ask, and clears any stale missing-key error
    /// once the active Quick Ask provider is ready.
    pub fn sync_quick_ask_model(&mut self) {
        if !self.quick_ask.custom_model_selected || self.quick_ask.model_id.trim().is_empty() {
            // The model of an open folder chat belongs to that chat and is not used.
            let (provider_id, provider, model_id) = if self.is_folder_preset_chat() {
                self.with_default_selection(|state| state.resolve_quick_ask_default_model())
            } else {
                self.resolve_quick_ask_default_model()
            };
            self.quick_ask.provider_id = provider_id;
            self.quick_ask.provider = provider;
            self.quick_ask.model_id = model_id;
        }
        self.clear_stale_quick_ask_missing_key_error();
        self.clear_quick_ask_loading_message();
    }

    /// Explicitly selects a model inside Quick Ask and closes its inline picker. Changes no
    /// model until everything is loaded.
    pub fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: impl Into<String>,
    ) {
        self.quick_ask.model_picker_open = false;
        if !self.is_everything_loaded() {
            return;
        }
        let model_id: String = model_id.into();
        self.quick_ask.provider_id = self.picked_provider_id(provider_id, provider, &model_id);
        self.quick_ask.provider = provider;
        self.quick_ask.model_id = model_id;
        self.quick_ask.custom_model_selected = true;
    }

    /// Returns the ordered list of selectable models for Quick Ask's inline model picker,
    /// placing configured/reachable providers ahead of unconfigured ones.
    #[must_use]
    pub fn quick_ask_model_options(&self) -> Vec<QuickAskModelOption> {
        let mut ready = Vec::new();
        let mut unready = Vec::new();
        let mut seen: HashSet<(Option<ProviderId>, ProviderKind, String)> = HashSet::new();
        let mut seen_kind_model: HashSet<(ProviderKind, String)> = HashSet::new();

        for cfg in &self.providers {
            if let Some(list) = self.models_by_provider_id.get(&cfg.id) {
                let is_configured = self.is_provider_ready(Some(cfg.id), cfg.kind);
                for model in list.iter().filter(|m| !m.supports_image_output) {
                    let key = (Some(cfg.id), cfg.kind, model.id.clone());
                    if !seen.insert(key) {
                        continue;
                    }
                    seen_kind_model.insert((cfg.kind, model.id.clone()));
                    let option = QuickAskModelOption {
                        provider_id: Some(cfg.id),
                        provider: cfg.kind,
                        provider_label: cfg.display_name.clone(),
                        model_id: model.id.clone(),
                        display_name: model.display_name.clone(),
                        is_configured,
                    };
                    if is_configured {
                        ready.push(option);
                    } else {
                        unready.push(option);
                    }
                }
            }
        }

        for model in self.models.iter().filter(|m| !m.supports_image_output) {
            if seen_kind_model.contains(&(model.provider_kind, model.id.clone())) {
                continue;
            }
            let cards = self.cards_offering_model(model.provider_kind, &model.id);
            let cards: Vec<Option<&ProviderConfig>> = if cards.is_empty() {
                vec![None]
            } else {
                cards.into_iter().map(Some).collect()
            };
            for card in cards {
                let provider_id = card.map(|c| c.id);
                let is_configured = self.is_provider_ready(provider_id, model.provider_kind);
                let key = (provider_id, model.provider_kind, model.id.clone());
                if !seen.insert(key) {
                    continue;
                }
                let option = QuickAskModelOption {
                    provider_id,
                    provider: model.provider_kind,
                    provider_label: card.map_or_else(
                        || model.provider_kind.display_name().to_owned(),
                        |c| c.display_name.clone(),
                    ),
                    model_id: model.id.clone(),
                    display_name: model.display_name.clone(),
                    is_configured,
                };
                if is_configured {
                    ready.push(option);
                } else {
                    unready.push(option);
                }
            }
        }

        ready.extend(unready);
        ready
    }
}
