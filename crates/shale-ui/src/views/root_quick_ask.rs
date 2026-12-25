//! Quick Ask: open, send, stop, promote to a chat and dismiss.

use gpui_kit::{Context, Focusable, Window};
use shale_core::{AppCommand, ConversationId, CoreEvent, ProviderId, ProviderKind};

use super::approval_keys::ApprovalKeyGuard;
use crate::provider_routing::NOTHING_CHANGED;
use crate::selection::AnswerSource;
use crate::state::{AppMode, PendingSend, QuickAskPaidAction};
use crate::status::AnnouncedAction;

use super::{PromotedAnswer, ShaleRootView};

impl ShaleRootView {
    /// Opens the in-window Quick Ask floating overlay over the current workspace mode,
    /// capturing the previously focused element so dismissing restores focus.
    pub fn open_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.pending_delete.is_some() {
            // Return focus to the control that opened the dialog before it is captured below.
            // The dialog's own buttons are not rendered once Quick Ask replaces it.
            self.cancel_pending_delete(window, cx);
        }
        // The folder dialog stays open below Quick Ask, and keeps the control it returns to.
        let is_above_folder_editor = self.is_folder_editor_on_top();
        if is_above_folder_editor {
            self.quick_ask_previous_focus = window.focused(cx);
        } else if !self.state.quick_ask_open {
            let qa_fh = self
                .quick_ask_input
                .as_ref()
                .map(|i| i.read(cx).focus_handle(cx));
            // Opened from a dialog overlay, Quick Ask takes over the control that overlay would
            // have returned to, because the overlay itself is closed below.
            self.capture_dialog_overlay_origin(window, cx);
            self.quick_ask_previous_focus = self
                .dialog_overlay_origin
                .take()
                .map(|(_, handle)| handle)
                .filter(|handle| qa_fh.as_ref() != Some(handle));
        }
        if self.state.folder_ui.editor.is_none() {
            self.dialog_overlay_origin = None;
        }
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.state.recording_global_shortcut = false;
        self.state.recording_in_app_action = None;
        self.state.in_app_shortcut_conflict = None;
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.state.quick_ask_open = true;
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.history_open = false;
        self.state.quick_ask.history_selected = 0;
        self.state.sync_quick_ask_model();
        let qa_input = self.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Ensures the Quick Ask input exists and gives it keyboard focus inside `window`.
    pub fn focus_quick_ask_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let qa_input = self.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// Toggles the in-window Quick Ask floating overlay without altering the underlying mode.
    pub fn toggle_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            self.dismiss_quick_ask(window, cx);
        } else {
            self.open_quick_ask(window, cx);
        }
    }

    /// Clears Quick Ask overlay state when navigating away to another view or overlay,
    /// archiving any active or partial answer so it remains recoverable from history.
    pub(crate) fn close_quick_ask_state(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask_open {
            let (was_streaming, req_id) = self.capture_quick_ask_stream_state();
            self.cancel_quick_ask(cx);
            self.state.quick_ask.model_picker_open = false;
            self.state.quick_ask.history_open = false;
            self.state.quick_ask.history_selected = 0;
            self.state.quick_ask.pending_over_budget_confirm = None;
            self.state.quick_ask.archive_and_clear_answer_with(
                self.state.window_id,
                was_streaming,
                req_id,
            );
            self.state.quick_ask_open = false;
            // A dialog overlay opened over Quick Ask would return to a control inside the card that
            // is closing here. Hand it the control Quick Ask itself would have returned to.
            if self.dialog_overlay_origin.is_some() {
                self.dialog_overlay_origin = self
                    .quick_ask_previous_focus
                    .take()
                    .map(|handle| (self.state.mode, handle));
            }
        }
        self.quick_ask_previous_focus = None;
    }

    /// Snapshots whether a Quick Ask stream is active and which request id should keep receiving
    /// trailing coalesced deltas if it is archived.
    fn capture_quick_ask_stream_state(&self) -> (bool, Option<u64>) {
        let qa = &self.state.quick_ask;
        let was_streaming = qa.is_streaming || qa.active_request_id.is_some();
        let request_id = qa.active_request_id.or(qa.stopped_request_id);
        (was_streaming, request_id)
    }

    /// Selects a model inside Quick Ask's inline picker and refocuses the prompt input (#157).
    pub(crate) fn select_quick_ask_model(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        model_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refusal = self.state.loading_message(NOTHING_CHANGED);
        self.state
            .select_quick_ask_model(provider_id, provider, model_id);
        if refusal.is_some() || !self.state.quick_ask.is_streaming {
            self.state.quick_ask.set_error(refusal, None);
        }
        let qa_input = self.ensure_quick_ask_input(window, cx);
        qa_input.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Streams an ephemeral Quick Ask answer in place inside the Quick Ask card (#114).
    pub(crate) fn submit_quick_ask(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.submit_quick_ask_inner(false, cx);
    }

    /// Runs the Quick Ask request that was waiting for the over-budget confirmation.
    pub(crate) fn confirm_over_budget_quick_ask(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.state.quick_ask.pending_over_budget_confirm.take() {
            Some(QuickAskPaidAction::Ask) => self.submit_quick_ask_inner(true, cx),
            Some(QuickAskPaidAction::OpenInChat) => self.promote_quick_ask_inner(true, window, cx),
            None => {}
        }
    }

    /// Holds a Quick Ask request behind the over-budget confirmation when one is needed.
    /// Returns `true` when the caller must stop without sending.
    fn hold_quick_ask_over_budget(
        &mut self,
        action: QuickAskPaidAction,
        cx: &mut Context<Self>,
    ) -> bool {
        let quick_ask = &self.state.quick_ask;
        let may_cost_money = !self.state.is_free_request(
            quick_ask.provider_id,
            quick_ask.provider,
            &quick_ask.model_id,
        );
        let hold = self.state.requires_over_budget_confirm(may_cost_money);
        if hold {
            self.state.clear_over_budget_confirms();
            self.state.quick_ask.pending_over_budget_confirm = Some(action);
            cx.notify();
        }
        hold
    }

    fn submit_quick_ask_inner(&mut self, bypass_budget_confirm: bool, cx: &mut Context<Self>) {
        // A new question would replace the answer before it is stored.
        if self.standalone_save.is_some() {
            return;
        }
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        if prompt.trim().is_empty() {
            return;
        }

        self.state.quick_ask.model_picker_open = false;

        if let Some(message) = self.state.undecided_quick_ask_message() {
            self.state.quick_ask.prompt = prompt;
            self.state.quick_ask.set_error(Some(message), None);
            cx.notify();
            return;
        }
        if self.state.is_quick_ask_provider_missing_key() {
            let provider_label = self.state.quick_ask_provider_label();
            self.state.quick_ask.prompt = prompt;
            let error = format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            );
            self.state
                .announce_error(format!("Quick Ask error: {error}"));
            self.state.quick_ask.set_error(Some(error), None);
            cx.notify();
            return;
        }

        let provider_id = match self.state.quick_ask_request_provider_id() {
            Ok(id) => id,
            Err(err) => {
                self.state.quick_ask.prompt = prompt;
                let model_id = self.state.quick_ask.model_id.clone();
                self.state
                    .quick_ask
                    .set_error(Some(format!("{model_id}: {err}")), None);
                cx.notify();
                return;
            }
        };

        if !bypass_budget_confirm && self.hold_quick_ask_over_budget(QuickAskPaidAction::Ask, cx) {
            return;
        }
        self.state.quick_ask.pending_over_budget_confirm = None;

        let request_id = self.state.quick_ask.next_request_id.max(1);
        self.state.quick_ask.next_request_id = request_id.saturating_add(1);
        let source = self.state.quick_ask_source(provider_id);

        self.standalone_save_failed = false;
        let (was_streaming, prev_req_id) = self.capture_quick_ask_stream_state();
        self.state.quick_ask.history_open = false;
        self.state.quick_ask.history_selected = 0;
        self.state.quick_ask.archive_and_clear_answer_with(
            self.state.window_id,
            was_streaming,
            prev_req_id,
        );
        self.state.quick_ask.answered_by = Some(Box::new(source.clone()));
        self.state.quick_ask.prompt = prompt.clone();
        self.state.quick_ask.answered_prompt = Some(prompt.clone());
        self.state.quick_ask.is_streaming = true;
        self.state.quick_ask.active_request_id = Some(request_id);
        let model = self.state.quick_ask_model_short_name();
        self.state.announce_start(
            AnnouncedAction::QuickAsk(request_id),
            format!("Response started — {model}"),
        );

        self.emit_command(AppCommand::RunQuickAsk {
            window_id: self.state.window_id,
            request_id,
            prompt,
            provider_id,
            provider: source.model.provider,
            model_id: source.model.model_id,
            params: source.params,
        });
        cx.notify();
    }

    /// Cancels any active in-place Quick Ask stream without dismissing the card (#114).
    pub(crate) fn cancel_quick_ask(&mut self, cx: &mut Context<Self>) {
        if self.state.quick_ask.is_streaming || self.state.quick_ask.active_request_id.is_some() {
            let request_id = self.state.quick_ask.active_request_id.take();
            self.state.quick_ask.stopped_request_id = request_id;
            self.state.quick_ask.is_streaming = false;
            self.state.quick_ask.response_status = Some(shale_core::MessageStatus::Cancelled);
            let model = self.state.quick_ask_model_short_name();
            self.state
                .announce_response_end(&shale_core::MessageStatus::Cancelled, &model);
            self.emit_command(AppCommand::CancelQuickAsk {
                window_id: self.state.window_id,
                request_id,
            });
            cx.notify();
        }
    }

    /// Promotes Quick Ask into Chat mode (and triggers generation when no clean matching answer exists) (#29).
    ///
    /// The question is the one whose answer is on screen, whatever the input holds by now. Text
    /// typed since then becomes the unsent draft of the opened chat.
    pub(crate) fn promote_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.promote_quick_ask_inner(false, window, cx);
    }

    fn promote_quick_ask_inner(
        &mut self,
        bypass_budget_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.standalone_save.is_some() {
            return;
        }
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let on_screen = self.state.quick_ask.question_on_screen().map(str::to_owned);
        let shows_answer = on_screen.is_some();
        let unsent_draft = on_screen
            .as_deref()
            .filter(|question| !typed.trim().is_empty() && question.trim() != typed.trim())
            .map(|_| typed.clone());
        let prompt = on_screen.unwrap_or_else(|| {
            if typed.trim().is_empty() {
                self.state.quick_ask.prompt.clone()
            } else {
                typed
            }
        });
        if prompt.trim().is_empty() {
            return;
        }
        self.state.quick_ask.model_picker_open = false;
        let standalone = self.state.standalone_quick_ask;
        // Only promote the in-place answer when it cleanly completed for this exact prompt.
        // Mid-stream, cancelled, or errored answers stream fresh in the new conversation.
        let can_promote_answer = self.state.quick_ask.has_promotable_answer_for(&prompt);
        // Promoting a finished answer only saves it, and so does a standalone window with any
        // answer that was asked for; anything else needs a provider and streams (and bills) a
        // new one.
        let only_saves =
            can_promote_answer || (standalone && self.state.quick_ask.was_asked(&prompt));
        if !only_saves && let Some(message) = self.state.undecided_quick_ask_message() {
            if !shows_answer {
                self.state.quick_ask.prompt = prompt;
            }
            self.state.quick_ask.set_error(Some(message), None);
            cx.notify();
            return;
        }
        // Saving text that already arrived needs no key, whatever state it ended in.
        let can_save_partial = standalone
            && self.state.quick_ask.was_asked(&prompt)
            && (!self.state.quick_ask.response.trim().is_empty()
                || self.state.quick_ask.visible_reasoning().is_some());
        if !can_promote_answer
            && !can_save_partial
            && self.state.is_quick_ask_provider_missing_key()
        {
            let provider_label = self.state.quick_ask_provider_label();
            if !shows_answer {
                self.state.quick_ask.prompt = prompt;
            }
            let error = format!(
                "{provider_label}: API key is not configured. Switch models or add a key in Settings → Providers."
            );
            self.state
                .announce_error(format!("Quick Ask error: {error}"));
            self.state.quick_ask.set_error(Some(error), None);
            cx.notify();
            return;
        }
        // An answer is only saved, with what wrote it. Anything else is sent and needs a card.
        let answered_by = self
            .state
            .quick_ask
            .answered_by
            .clone()
            .filter(|_| only_saves);
        let source = if let Some(source) = answered_by {
            *source
        } else {
            let provider_id = match self.state.quick_ask_request_provider_id() {
                Ok(id) => id,
                // The chat says which card it needs once the user continues it.
                Err(_) if only_saves => {
                    let id = self.state.quick_ask.provider_id;
                    id.or(Some(ProviderId::UNRESOLVED))
                }
                Err(err) => {
                    if !shows_answer {
                        self.state.quick_ask.prompt = prompt;
                    }
                    let model_id = self.state.quick_ask.model_id.clone();
                    self.state
                        .quick_ask
                        .set_error(Some(format!("{model_id}: {err}")), None);
                    cx.notify();
                    return;
                }
            };
            self.state.quick_ask_source(provider_id)
        };
        if !only_saves
            && !bypass_budget_confirm
            && self.hold_quick_ask_over_budget(QuickAskPaidAction::OpenInChat, cx)
        {
            return;
        }
        self.state.quick_ask.pending_over_budget_confirm = None;
        let (was_streaming, req_id) = self.capture_quick_ask_stream_state();
        self.cancel_quick_ask(cx);
        // `quick_ask.prompt` mirrors the input. Writing the question on screen there would look
        // like an edit on the next render and clear the answer.
        if !shows_answer {
            self.state.quick_ask.prompt = prompt.clone();
        }
        if standalone {
            self.save_standalone_quick_ask(prompt, source, unsent_draft, cx);
            return;
        }
        if unsent_draft.is_some() {
            // Moved, not copied, so the text is not asked again when Quick Ask reopens.
            self.state.quick_ask.prompt.clear();
            if let Some(input) = &self.quick_ask_input {
                input.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
        let response = if can_promote_answer {
            self.state.quick_ask.response.clone()
        } else {
            String::new()
        };
        let reasoning = if can_promote_answer {
            self.state.quick_ask.visible_reasoning().map(str::to_owned)
        } else {
            None
        };
        let usage = if can_promote_answer {
            self.state.quick_ask.usage
        } else {
            None
        };
        let latency = if can_promote_answer {
            self.state.quick_ask.latency
        } else {
            None
        };
        let pricing = if can_promote_answer {
            self.state.quick_ask.pricing
        } else {
            None
        };
        let kept = Box::new(self.state.quick_ask.clone());

        // Clear stale answer state so reopening Quick Ask never pairs an old answer with a new
        // prompt. When a partial/errored/cancelled answer is not saved as the chat reply, archive
        // it into history so it remains recoverable.
        self.state.quick_ask.history_open = false;
        self.state.quick_ask.history_selected = 0;
        if can_promote_answer {
            self.state.quick_ask.clear_answer();
        } else {
            self.state.quick_ask.archive_and_clear_answer_with(
                self.state.window_id,
                was_streaming,
                req_id,
            );
        }
        self.standalone_save_failed = false;

        if response.trim().is_empty() {
            // The engine creates a persisted conversation and immediately streams a reply.
            let request_id = self.state.begin_create_conversation();
            let title: String = prompt.chars().take(48).collect();
            self.state.pending_sends.push(PendingSend {
                request_id,
                content: prompt.clone(),
                attachments: Vec::new(),
                provider_id: source.model.provider_id,
                provider: source.model.provider,
                model_id: source.model.model_id.clone(),
                params: source.params.clone(),
                use_knowledge: false,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            let conversation_id = ConversationId::new();
            self.emit_command(AppCommand::StartConversation {
                request_id: Some(request_id),
                conversation_id,
                title: Some(title),
                folder_id: None,
                selection: Some((source.model.clone(), source.params.clone())),
                preset_id: self.state.preset_for_command(source.preset_id),
                content: prompt,
                attachments: Vec::new(),
                provider_id: source.model.provider_id,
                provider: source.model.provider,
                model_id: source.model.model_id,
                params: source.params,
                use_knowledge: false,
                knowledge_overrides: self.state.draft_knowledge_overrides.clone(),
            });
            self.composer_message_sent(conversation_id, cx);
            if let Some(text) = unsent_draft {
                self.keep_quick_ask_draft(conversation_id, Some(request_id), text);
            }
        } else {
            let answer = PromotedAnswer {
                text: response,
                reasoning,
                status: shale_core::MessageStatus::Complete,
                usage,
                latency,
                pricing,
            };
            let conversation_id =
                self.emit_promotion(prompt, source, Some(answer), unsent_draft.clone(), false);
            self.promoting_quick_ask = Some((conversation_id, kept));
            if let Some(text) = unsent_draft {
                self.keep_quick_ask_draft(conversation_id, None, text);
            }
        }

        // Cmd/Ctrl+Enter may still be held, and must not send the draft in the chat composer too.
        ApprovalKeyGuard::update(cx, ApprovalKeyGuard::ignore_enter_until_release);
        self.set_mode(AppMode::Chat, window, cx);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// Drops the kept answer once its chat is stored, or shows it again if that failed.
    pub(super) fn settle_quick_ask_promotion(&mut self, event: &CoreEvent) {
        let failed = match event {
            CoreEvent::ConversationLoaded { tree } => Some((tree.conversation().id, false)),
            CoreEvent::QuickAskPromotionFailed {
                conversation_id, ..
            } => Some((*conversation_id, true)),
            _ => None,
        };
        let Some((_, failed)) = failed.filter(|(id, _)| {
            self.promoting_quick_ask
                .as_ref()
                .is_some_and(|(promoting, _)| promoting == id)
        }) else {
            return;
        };
        let kept = self.promoting_quick_ask.take();
        if let Some((_, kept)) = kept.filter(|_| failed) {
            let quick_ask = &mut self.state.quick_ask;
            // A question asked since then has its own answer.
            if quick_ask.answered_prompt.is_none() {
                quick_ask.answered_prompt = kept.answered_prompt;
                quick_ask.response = kept.response;
                quick_ask.reasoning = kept.reasoning;
                quick_ask.reasoning_expanded = kept.reasoning_expanded;
                quick_ask.response_status = kept.response_status;
                quick_ask.usage = kept.usage;
                quick_ask.latency = kept.latency;
                quick_ask.answered_by = kept.answered_by;
                quick_ask.pricing = kept.pricing;
                quick_ask.provider_id = kept.provider_id;
                quick_ask.provider = kept.provider;
                quick_ask.model_id = kept.model_id;
                quick_ask.custom_model_selected = kept.custom_model_selected;
                self.standalone_save_failed = true;
            }
        }
    }

    /// Saves the standalone window's exchange as a conversation. The window has no thread to
    /// stream a fresh reply into, so an unfinished answer is kept with its status. It closes
    /// once the engine confirms the save, and until then the answer stays on screen.
    fn save_standalone_quick_ask(
        &mut self,
        prompt: String,
        source: AnswerSource,
        unsent_draft: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let quick_ask = &self.state.quick_ask;
        let answer = quick_ask.was_asked(&prompt).then(|| PromotedAnswer {
            text: quick_ask.response.clone(),
            reasoning: quick_ask.visible_reasoning().map(str::to_owned),
            status: quick_ask
                .response_status
                .clone()
                .unwrap_or(shale_core::MessageStatus::Cancelled),
            usage: quick_ask.usage,
            latency: quick_ask.latency,
            pricing: quick_ask.pricing,
        });
        self.standalone_save =
            Some(self.emit_promotion(prompt, source, answer, unsent_draft, false));
        cx.notify();
    }

    /// Allocates a `ConversationId` for a promoted Quick Ask or Arena exchange and
    /// sends it to the engine. [`Self::emit_command`] records it as pending so the
    /// multi-window `ConversationLoaded` filter switches this window directly to
    /// the promoted thread while leaving other windows on their own selections.
    pub(super) fn emit_promote_to_chat(
        &mut self,
        prompt: String,
        answer: PromotedAnswer,
        source: AnswerSource,
        is_from_outside: bool,
    ) -> ConversationId {
        self.emit_promotion(prompt, source, Some(answer), None, is_from_outside)
    }

    /// Emits the promotion itself. Without an `answer` the engine asks the prompt.
    fn emit_promotion(
        &mut self,
        prompt: String,
        source: AnswerSource,
        answer: Option<PromotedAnswer>,
        unsent_draft: Option<String>,
        is_from_outside: bool,
    ) -> ConversationId {
        // The ID is what marks the text of a chat as imported.
        let conversation_id = if is_from_outside {
            ConversationId::new_foreign()
        } else {
            ConversationId::new()
        };
        if !self.state.standalone_quick_ask {
            self.discard_dictation_when_leaving_chat(Some(conversation_id));
            self.state.highlighted_message_id = None;
        }
        let (response, reasoning, response_status, usage, latency, pricing) = match answer {
            Some(answer) => (
                answer.text,
                answer.reasoning,
                Some(answer.status),
                answer.usage,
                answer.latency,
                answer.pricing,
            ),
            None => (String::new(), None, None, None, None, None),
        };
        self.emit_command(AppCommand::PromoteQuickAsk {
            window_id: self.state.window_id,
            conversation_id: Some(conversation_id),
            prompt,
            response,
            reasoning,
            response_status,
            unsent_draft,
            provider_id: source.model.provider_id,
            provider: source.model.provider,
            model_id: source.model.model_id,
            model_chosen: source.model.chosen_by_user,
            params: source.params,
            usage,
            latency,
            pricing,
            preset_id: self.state.preset_for_command(source.preset_id),
        });
        conversation_id
    }

    /// Transfers Quick Ask's prompt into the Arena composer and opens Arena mode (#29).
    pub(crate) fn open_quick_ask_in_arena(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self
            .quick_ask_input
            .as_ref()
            .map(|i| i.read(cx).value().to_string())
            .unwrap_or_default();
        let prompt = if typed.trim().is_empty() {
            self.state.quick_ask.prompt.clone()
        } else {
            typed
        };
        let (was_streaming, req_id) = self.capture_quick_ask_stream_state();
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.history_open = false;
        self.state.quick_ask.history_selected = 0;
        self.state.quick_ask.pending_over_budget_confirm = None;
        self.state.quick_ask.archive_and_clear_answer_with(
            self.state.window_id,
            was_streaming,
            req_id,
        );
        let arena_input = self.ensure_arena_composer_input(window, cx);
        if !prompt.trim().is_empty() {
            self.state.quick_ask.prompt = prompt.clone();
            arena_input.update(cx, |s, cx| {
                s.set_value(prompt, window, cx);
            });
        }
        self.set_mode(AppMode::Arena, window, cx);
        arena_input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Toggles the inline recent Quick Ask history drawer, closing the model picker when opening.
    pub(crate) fn toggle_quick_ask_history(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.quick_ask.history_open;
        self.state.quick_ask.history_open = next && !self.state.quick_ask.history.is_empty();
        if self.state.quick_ask.history_open {
            self.state.quick_ask.model_picker_open = false;
            self.state.quick_ask.history_selected = 0;
        }
        cx.notify();
    }

    /// Restores a saved Quick Ask history entry into the card and focuses the prompt input.
    pub(crate) fn recall_quick_ask_history(
        &mut self,
        entry_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.standalone_save.is_some() {
            return;
        }
        let (was_streaming, req_id) = self.capture_quick_ask_stream_state();
        self.cancel_quick_ask(cx);
        let restored = self.state.quick_ask.restore_history_entry(
            self.state.window_id,
            entry_id,
            was_streaming,
            req_id,
        );
        if let Some(entry) = restored {
            self.standalone_save_failed = false;
            let qa_input = self.ensure_quick_ask_input(window, cx);
            let prompt = entry.prompt;
            qa_input.update(cx, |input, cx| {
                input.set_value(prompt, window, cx);
                input.focus(window, cx);
            });
            cx.notify();
        }
    }

    /// Undoes the most recent Quick Ask dismissal or replacement by restoring the newest entry.
    pub(crate) fn undo_quick_ask_dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry_id) = self.state.quick_ask.history.front().map(|entry| entry.id) else {
            return;
        };
        self.recall_quick_ask_history(entry_id, window, cx);
    }

    /// Recalls a history entry and promotes it directly into a full chat conversation.
    pub(crate) fn promote_quick_ask_history_entry(
        &mut self,
        entry_id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.standalone_save.is_some() {
            return;
        }
        self.recall_quick_ask_history(entry_id, window, cx);
        self.promote_quick_ask(window, cx);
    }

    /// Removes one saved exchange from ephemeral Quick Ask history.
    pub(crate) fn remove_quick_ask_history_entry(&mut self, entry_id: u64, cx: &mut Context<Self>) {
        if self.state.quick_ask.remove_history_entry(entry_id) {
            cx.notify();
        }
    }

    /// Clears all ephemeral Quick Ask history entries without touching promoted chats.
    pub(crate) fn clear_quick_ask_history(&mut self, cx: &mut Context<Self>) {
        self.state.quick_ask.clear_history();
        cx.notify();
    }

    /// Closes the topmost transient layer inside the Quick Ask card (model picker, recent
    /// history drawer, then the over-budget confirmation). Returns `false` when there is none
    /// and Escape should dismiss the card itself.
    pub(super) fn dismiss_quick_ask_transient(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let quick_ask = &mut self.state.quick_ask;
        if quick_ask.model_picker_open {
            quick_ask.model_picker_open = false;
        } else if quick_ask.history_open {
            quick_ask.history_open = false;
        } else if quick_ask.pending_over_budget_confirm.is_some()
            || self.state.active_pending_paid_command().is_some()
        {
            self.state.clear_over_budget_confirms();
        } else {
            return false;
        }
        self.ensure_quick_ask_input(window, cx)
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
        true
    }

    /// Dismisses Quick Ask overlay (or closes the window in standalone `--quick-ask` mode) (#29).
    /// Any active, partial, or completed exchange is archived into history before clearing.
    pub fn dismiss_quick_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (was_streaming, req_id) = self.capture_quick_ask_stream_state();
        self.cancel_quick_ask(cx);
        self.state.quick_ask.model_picker_open = false;
        self.state.quick_ask.history_open = false;
        self.state.quick_ask.history_selected = 0;
        self.state.quick_ask.pending_over_budget_confirm = None;
        self.state.quick_ask.archive_and_clear_answer_with(
            self.state.window_id,
            was_streaming,
            req_id,
        );
        if self.state.standalone_quick_ask {
            window.remove_window();
            return;
        }
        self.state.quick_ask_open = false;
        if self.state.mode != AppMode::Chat {
            // The card was the only place that showed this question.
            self.state.pending_paid_command = None;
        }
        if let Some(prev) = self.quick_ask_previous_focus.take() {
            prev.focus(window, cx);
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Switches a workspace window to Chat mode, dismisses transient overlays, and loads
    /// `conversation_id` (used when promoting from the standalone floating Quick Ask panel).
    pub fn open_conversation_in_chat(
        &mut self,
        conversation_id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_command_palette(window, cx);
        self.close_model_picker(window, cx);
        self.close_quick_ask_state(cx);
        self.state.global_search_open = false;
        self.state.keyboard_cheatsheet_open = false;
        self.state.notification_history_open = false;
        self.set_mode(AppMode::Chat, window, cx);
        self.emit_navigation(AppCommand::SelectConversation { conversation_id });
        self.focus_handle.focus(window, cx);
        cx.notify();
    }
}
