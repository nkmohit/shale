//! Quick Ask: its question, answer and model.

use std::collections::{HashSet, VecDeque};

use crate::fallback::is_missing_key_error;
use crate::selection::AnswerSource;
use shale_core::{
    DEFAULT_MODEL_ID, MessageStatus, ModelInfo, ProviderConfig, ProviderId, ProviderKind,
    ReplyPricing, ResponseLatency, StreamErrorKind, TokenUsage, WindowId,
};

use super::ShaleUiState;
use super::models::short_model_label;

/// Maximum number of dismissed, cancelled, or replaced Quick Ask exchanges kept in memory.
pub const MAX_QUICK_ASK_HISTORY: usize = 20;

/// Snapshot of a dismissed, cancelled, or replaced Quick Ask exchange retained in memory
/// so the user can undo dismissal, browse recent exchanges, or promote one to a chat.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickAskHistoryEntry {
    pub id: u64,
    pub prompt: String,
    pub response: String,
    pub reasoning: Option<String>,
    pub reasoning_expanded: Option<bool>,
    pub error: Option<String>,
    pub error_kind: Option<StreamErrorKind>,
    pub answered_by: Option<Box<AnswerSource>>,
    pub provider_id: Option<ProviderId>,
    pub provider: ProviderKind,
    pub model_id: String,
    pub custom_model_selected: bool,
    pub latency: Option<ResponseLatency>,
    pub usage: Option<TokenUsage>,
    pub pricing: Option<ReplyPricing>,
    pub response_status: Option<MessageStatus>,
    /// Request that was stopped while archiving so late coalesced deltas and completion metadata
    /// attach to this saved entry instead of being lost.
    pub stopped_request: Option<(WindowId, u64)>,
    /// Whether this exchange was still streaming when archived.
    pub was_streaming: bool,
}

impl QuickAskHistoryEntry {
    /// Returns `true` when this saved exchange holds a cleanly completed answer.
    #[must_use]
    pub fn has_promotable_answer(&self) -> bool {
        !self.prompt.trim().is_empty()
            && self.error.is_none()
            && self.response_status == Some(MessageStatus::Complete)
            && !self.response.trim().is_empty()
    }

    /// Returns a compact single-line preview of the answer, error, or reasoning trace.
    #[must_use]
    pub fn preview_text(&self) -> Option<String> {
        let first_line = |text: &str| {
            text.lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        };
        first_line(&self.response)
            .or_else(|| self.error.as_deref().and_then(first_line))
            .or_else(|| self.reasoning.as_deref().and_then(first_line))
    }
}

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
    pub error_kind: Option<StreamErrorKind>,
    pub error_details_open: bool,
    /// Request held until the user confirms spending past the monthly budget.
    pub pending_over_budget_confirm: Option<QuickAskPaidAction>,
    /// Bounded recent dismissed, cancelled, or replaced exchanges (newest at the front).
    pub history: VecDeque<QuickAskHistoryEntry>,
    /// Monotonic identifier assigned to each archived history entry.
    pub next_history_id: u64,
    /// Whether the inline recent-history drawer is expanded inside the Quick Ask card.
    pub history_open: bool,
    /// Keyboard-highlighted row in the open history drawer (0 = newest).
    pub history_selected: usize,
    /// Keeps `sync_quick_ask_model` from overwriting the displayed model chip while a recalled
    /// history entry is shown, without permanently pinning `custom_model_selected`.
    pub showing_recalled_answer: bool,
}

impl QuickAskState {
    /// Sets the displayed error banner text and its classification, collapsing
    /// the technical details disclosure whenever the error changes.
    pub fn set_error(&mut self, error: Option<String>, kind: Option<StreamErrorKind>) {
        self.error = error;
        self.error_kind = kind;
        self.error_details_open = false;
    }

    /// Clears the displayed error banner text, its classification, and its disclosure state.
    pub fn clear_error(&mut self) {
        self.set_error(None, None);
    }

    /// Clears the ephemeral in-place answer, reasoning, error, latency, usage, and provenance.
    /// Does not discard saved entries in [`Self::history`].
    pub fn clear_answer(&mut self) {
        self.answered_prompt = None;
        self.answered_by = None;
        self.response.clear();
        self.reasoning = None;
        self.reasoning_expanded = None;
        self.clear_error();
        self.latency = None;
        self.usage = None;
        self.pricing = None;
        self.response_status = None;
        self.stopped_request_id = None;
        self.showing_recalled_answer = false;
    }

    /// Returns `true` when the active exchange holds enough state to preserve in history.
    #[must_use]
    pub fn has_archivable_exchange(&self) -> bool {
        let Some(prompt) = self.answered_prompt.as_deref() else {
            return false;
        };
        if prompt.trim().is_empty() {
            return false;
        }
        self.is_streaming
            || self.active_request_id.is_some()
            || !self.response.trim().is_empty()
            || self.visible_reasoning().is_some()
            || self.error.is_some()
            || matches!(
                self.response_status,
                Some(MessageStatus::Cancelled | MessageStatus::EndedEarly(_))
            )
    }

    /// Archives the active exchange (if worth keeping) and clears the in-place answer slot.
    pub fn archive_and_clear_answer(&mut self, window_id: WindowId) -> Option<u64> {
        let was_streaming = self.is_streaming || self.active_request_id.is_some();
        let request_id = self.active_request_id.or(self.stopped_request_id);
        self.archive_and_clear_answer_with(window_id, was_streaming, request_id)
    }

    /// Archives the active exchange using streaming metadata captured before cancellation,
    /// then clears the in-place answer slot.
    pub fn archive_and_clear_answer_with(
        &mut self,
        window_id: WindowId,
        was_streaming: bool,
        request_id: Option<u64>,
    ) -> Option<u64> {
        let prompt = self
            .answered_prompt
            .clone()
            .filter(|prompt| !prompt.trim().is_empty());
        let archivable = self.has_archivable_exchange() || (was_streaming && prompt.is_some());
        let archived_id = if archivable && let Some(prompt) = prompt {
            let response_status = if was_streaming && self.response_status.is_none() {
                Some(MessageStatus::Cancelled)
            } else {
                self.response_status.clone()
            };
            let track_stopped = was_streaming
                || (matches!(response_status, Some(MessageStatus::Cancelled))
                    && self.stopped_request_id.is_some());
            let stopped_request = request_id
                .filter(|_| track_stopped)
                .map(|id| (window_id, id));
            let id = self.next_history_id.max(1);
            self.next_history_id = id.saturating_add(1);
            let entry = QuickAskHistoryEntry {
                id,
                prompt,
                response: self.response.clone(),
                reasoning: self.reasoning.clone(),
                reasoning_expanded: self.reasoning_expanded,
                error: self.error.clone(),
                error_kind: self.error_kind.clone(),
                answered_by: self.answered_by.clone(),
                provider_id: self.provider_id,
                provider: self.provider,
                model_id: self.model_id.clone(),
                custom_model_selected: self.custom_model_selected,
                latency: self.latency,
                usage: self.usage,
                pricing: self.pricing,
                response_status,
                stopped_request,
                was_streaming,
            };
            while self.history.len() >= MAX_QUICK_ASK_HISTORY {
                self.history.pop_back();
            }
            self.history.push_front(entry);
            self.history_selected = 0;
            Some(id)
        } else {
            None
        };
        self.clear_answer();
        if archived_id.is_some() {
            self.is_streaming = false;
            self.active_request_id = None;
        }
        archived_id
    }

    /// Restores `entry_id` into the active card, removing it from history and archiving any
    /// currently visible exchange first so browsing history never loses the active answer.
    pub fn restore_history_entry(
        &mut self,
        window_id: WindowId,
        entry_id: u64,
        current_was_streaming: bool,
        current_request_id: Option<u64>,
    ) -> Option<QuickAskHistoryEntry> {
        let pos = self.history.iter().position(|entry| entry.id == entry_id)?;
        let entry = self.history.remove(pos)?;
        // Archive the replaced exchange after removing the target so a full history never evicts
        // an unrelated older entry unnecessarily.
        let _ = self.archive_and_clear_answer_with(
            window_id,
            current_was_streaming,
            current_request_id,
        );
        self.prompt = entry.prompt.clone();
        self.answered_prompt = Some(entry.prompt.clone());
        self.answered_by = entry.answered_by.clone();
        self.response = entry.response.clone();
        self.reasoning = entry.reasoning.clone();
        self.reasoning_expanded = entry.reasoning_expanded;
        self.set_error(entry.error.clone(), entry.error_kind.clone());
        self.provider_id = entry.provider_id;
        self.provider = entry.provider;
        self.model_id = entry.model_id.clone();
        self.custom_model_selected = entry.custom_model_selected;
        self.latency = entry.latency;
        self.usage = entry.usage;
        self.pricing = entry.pricing;
        self.response_status = entry.response_status.clone();
        self.is_streaming = false;
        self.active_request_id = None;
        self.stopped_request_id = entry
            .stopped_request
            .and_then(|(wid, rid)| (wid == window_id).then_some(rid));
        self.model_picker_open = false;
        self.history_open = false;
        self.history_selected = 0;
        self.pending_over_budget_confirm = None;
        self.showing_recalled_answer = true;
        Some(entry)
    }

    /// Restores the most recently archived exchange (undo dismissal).
    pub fn undo_last_dismiss(&mut self, window_id: WindowId) -> Option<QuickAskHistoryEntry> {
        let entry_id = self.history.front().map(|entry| entry.id)?;
        let was_streaming = self.is_streaming || self.active_request_id.is_some();
        let req_id = self.active_request_id.or(self.stopped_request_id);
        self.restore_history_entry(window_id, entry_id, was_streaming, req_id)
    }

    /// Removes one entry from [`Self::history`] and clamps drawer state.
    pub fn remove_history_entry(&mut self, entry_id: u64) -> bool {
        let Some(pos) = self.history.iter().position(|entry| entry.id == entry_id) else {
            return false;
        };
        self.history.remove(pos);
        if self.history.is_empty() {
            self.history_open = false;
            self.history_selected = 0;
        } else {
            self.history_selected = self.history_selected.min(self.history.len() - 1);
        }
        true
    }

    /// Clears all ephemeral Quick Ask history entries without touching promoted conversations.
    pub fn clear_history(&mut self) {
        self.history.clear();
        self.history_open = false;
        self.history_selected = 0;
    }

    /// Returns the mutable history entry still tracking a just-stopped request in `window_id`.
    pub(super) fn find_stopped_history_entry_mut(
        &mut self,
        window_id: WindowId,
        request_id: u64,
    ) -> Option<&mut QuickAskHistoryEntry> {
        self.history
            .iter_mut()
            .find(|entry| entry.stopped_request == Some((window_id, request_id)))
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
            error_kind: None,
            error_details_open: false,
            pending_over_budget_confirm: None,
            history: VecDeque::new(),
            next_history_id: 1,
            history_open: false,
            history_selected: 0,
            showing_recalled_answer: false,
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
            self.quick_ask.clear_error();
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

    /// Returns a compact display label for a `(provider_id, provider, model_id)` tuple.
    #[must_use]
    pub fn quick_ask_model_label_for(
        &self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: &str,
    ) -> String {
        if let Some(pid) = provider_id
            && let Some(list) = self.models_by_provider_id.get(&pid)
            && let Some(model) = list.iter().find(|m| m.id == model_id)
        {
            return model.display_name.clone();
        }
        self.models
            .iter()
            .find(|m| m.id == model_id && m.provider_kind == provider)
            .or_else(|| self.models.iter().find(|m| m.id == model_id))
            .map_or_else(|| short_model_label(model_id), |m| m.display_name.clone())
    }

    /// Returns a compact display label for the currently selected Quick Ask model.
    #[must_use]
    pub fn quick_ask_model_short_name(&self) -> String {
        self.quick_ask_model_label_for(
            self.quick_ask.provider_id,
            self.quick_ask.provider,
            &self.quick_ask.model_id,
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
    /// explicitly chose a model inside Quick Ask or a recalled history entry is on screen,
    /// and clears any stale missing-key error once the active Quick Ask provider is ready.
    pub fn sync_quick_ask_model(&mut self) {
        if !self.quick_ask.showing_recalled_answer
            && (!self.quick_ask.custom_model_selected || self.quick_ask.model_id.trim().is_empty())
        {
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
        self.quick_ask.showing_recalled_answer = false;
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
