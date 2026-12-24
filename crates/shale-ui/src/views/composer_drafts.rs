//! Keeps the composer's unsent contents with the chat they were written for.
//!
//! The engine owns the drafts ([`AppCommand::SaveComposerDraft`]). This module reports the
//! composer after a short pause in typing, swaps its contents when the window shows another
//! chat, and takes back messages that could not be saved.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use gpui_kit::{App, Context, Global, Task, WeakEntity, Window};
use shale_core::{
    AppCommand, Attachment, AttachmentId, ComposerTarget, ConversationId, CoreEvent,
    MentionCategory, MessageId, UnsentDraft,
};

use super::ShaleRootView;
use crate::state::{AppMode, ModelSelection};

use super::mcp_context::ActivePromptVarFill;

/// Pause in typing after which the draft is stored.
const DRAFT_SAVE_DELAY: Duration = Duration::from_millis(500);

/// An edit that could not be saved, waiting for its chat to be shown again.
struct RejectedEdit {
    target_message_id: MessageId,
    content: String,
    attachments: Vec<Attachment>,
}

/// What this window has told the engine about its composer.
#[derive(Default)]
pub(super) struct ComposerDrafts {
    /// Chat the composer contents belong to; `None` while no chat is open.
    slot: Option<ConversationId>,
    request_seq: u64,
    /// The engine was asked for the draft of `slot` since the window switched to it.
    requested: bool,
    /// Its answer is still on the way.
    loading: bool,
    /// Contents at the last save or load, to tell whether there is anything to report.
    saved_text: String,
    saved_attachments: Vec<AttachmentId>,
    /// The next save must report everything, even if nothing seems to have changed. The engine has
    /// the draft it handed out only as such, and what this window saved before the answer came may
    /// differ from what the composer holds now.
    must_report_all: bool,
    /// The chat that text written without a chat went to. A file chosen with that text follows it.
    new_chat: Option<ConversationId>,
    /// Attachments seen by the last render, which is where changes to them are noticed.
    rendered_attachments: Vec<AttachmentId>,
    save_task: Option<Task<()>>,
    /// Chats this window has sent to, so that only the sender takes a rejected message back.
    sent_to: HashSet<ConversationId>,
    rejected_edits: HashMap<ConversationId, RejectedEdit>,
    /// Text typed into Quick Ask after a question that is being opened as a chat.
    from_quick_ask: HashMap<ConversationId, QuickAskDraft>,
    /// What else belongs to the drafts of chats that this window does not show now.
    set_aside: HashMap<Option<ConversationId>, SetAside>,
}

struct QuickAskDraft {
    /// Request that creates the chat, if the question is still to be answered.
    request_id: Option<u64>,
    text: String,
}

/// Parts of a draft that are not stored: open template fields, the mark of a text that must not
/// run as a command, and the model of a first message that could not be sent.
#[derive(Default)]
struct SetAside {
    prompt_vars: Option<ActivePromptVarFill>,
    plain_text: Option<String>,
    model: Option<ModelSelection>,
}

/// Facts about an event that applying it to the state erases.
#[derive(Default)]
pub(super) struct DraftEventContext {
    /// Chat that the event loads.
    loaded: Option<ConversationId>,
    /// The user picked that chat, so it is not a new chat for text written without one.
    picked_by_user: bool,
    is_new_chat: bool,
    may_be_idle: bool,
}

/// Every open window's root view, so that drafts can be reported before the application quits.
#[derive(Default)]
struct OpenRootViews(Vec<WeakEntity<ShaleRootView>>);

impl Global for OpenRootViews {}

/// Reports the drafts and unsaved chat settings of all windows to the engine. Call this before the
/// engine shuts down.
pub fn flush_composer_drafts(cx: &mut App) {
    let views = cx
        .try_global::<OpenRootViews>()
        .map(|open| open.0.clone())
        .unwrap_or_default();
    for view in views {
        let _ = view.update(cx, |view, cx| {
            view.save_composer_draft(true, cx);
            // An edited system prompt of a chat is otherwise saved after a pause.
            view.bind_edited_conversation();
        });
    }
}

fn attachment_ids(attachments: &[Attachment]) -> Vec<AttachmentId> {
    attachments.iter().map(|a| a.id).collect()
}

impl ShaleRootView {
    /// Starts tracking the composer of a new window.
    pub(super) fn init_composer_drafts(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.drafts.slot = self.state.active_conversation_id();
        let this = cx.weak_entity();
        let open = cx.default_global::<OpenRootViews>();
        open.0.retain(|view| view.upgrade().is_some());
        open.0.push(this.clone());

        // A closed window must hand its draft back, or the next one that opens the chat would
        // not get it. The view usually outlives its window for a while; if not, `on_release`
        // runs instead.
        let this_window = window.window_handle().window_id();
        self._subscriptions
            .push(cx.on_window_closed(move |cx, closed| {
                if closed == this_window {
                    let _ = this.update(cx, |view, cx| view.save_composer_draft(true, cx));
                }
            }));
        self._subscriptions
            .push(cx.on_release(|view, cx| view.save_composer_draft(true, cx)));
    }

    /// Moves keyboard focus to the composer, unless something else is in front of it.
    pub(crate) fn focus_composer(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.mode == AppMode::Chat
            && !self.state.standalone_quick_ask
            && !self.has_modal_overlay_open()
        {
            self.composer_input.update(cx, |s, cx| s.focus(window, cx));
        }
    }

    /// Replaces the composer text as one edit that Undo reverts. `set_value` would drop the
    /// undo history.
    pub(super) fn replace_composer_text_undoably(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composer_input
            .update(cx, |s, cx| s.replace_all(text, window, cx));
    }

    /// Stores the draft once the user has stopped typing for a moment.
    pub(super) fn schedule_composer_draft_save(&mut self, cx: &mut Context<Self>) {
        self.drafts.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DRAFT_SAVE_DELAY).await;
            let _ = this.update(cx, |view, cx| view.save_composer_draft(false, cx));
        }));
    }

    /// Notices attachments that were added or removed since the last render.
    pub(super) fn watch_composer_attachments(&mut self, cx: &mut Context<Self>) {
        let attachments = &self.state.composer_attachments;
        let unchanged = attachments.iter().map(|a| a.id).eq(self
            .drafts
            .rendered_attachments
            .iter()
            .copied());
        if !unchanged {
            self.drafts.rendered_attachments = attachment_ids(attachments);
            self.schedule_composer_draft_save(cx);
        }
    }

    /// Records a message from the composer that is on its way to `conversation_id`. The composer
    /// is already empty, and the engine keeps the message until it is saved.
    pub(super) fn composer_message_sent(&mut self, conversation_id: ConversationId, cx: &mut App) {
        self.drafts.sent_to.insert(conversation_id);
        // Also without a chat: a first message goes to a chat that does not exist yet.
        if self.drafts.slot.is_none_or(|slot| slot == conversation_id) {
            self.save_composer_draft(false, cx);
        }
    }

    /// The draft as it stands. An edited message is not a draft: while Edit & Branch borrows the
    /// composer, this is the text that was set aside.
    fn unsent_text(&self, cx: &App) -> String {
        self.state.stashed_draft().map_or_else(
            || self.composer_input.read(cx).value().to_string(),
            |d| d.0.to_owned(),
        )
    }

    fn unsent_attachments(&self) -> &[Attachment] {
        self.state
            .stashed_draft()
            .map_or(&self.state.composer_attachments[..], |d| d.1)
    }

    /// Reports the draft to the engine if it changed. With `closing` the window also gives it up,
    /// because it stops showing the chat.
    fn save_composer_draft(&mut self, closing: bool, cx: &mut App) {
        self.drafts.save_task = None;
        if self.state.standalone_quick_ask {
            return;
        }
        let mut text = self.unsent_text(cx);
        if closing {
            // Pages still loading cannot reach this draft any more, so keep what was typed.
            for url in self.state.draft_url_fetches() {
                if !text.is_empty() && !text.ends_with(char::is_whitespace) {
                    text.push(' ');
                }
                text.push_str(&format!("{} {url} ", MentionCategory::Url.as_prefix()));
            }
        }
        let ids = attachment_ids(self.unsent_attachments());
        let attachments_changed = ids != self.drafts.saved_attachments;
        let changed =
            self.drafts.must_report_all || attachments_changed || text != self.drafts.saved_text;
        if !changed && !(closing && self.drafts.requested) {
            return;
        }
        let send_attachments = attachments_changed || self.drafts.must_report_all;
        let attachments = send_attachments.then(|| self.unsent_attachments().to_vec());
        self.drafts.must_report_all = false;
        self.drafts.saved_text.clone_from(&text);
        self.drafts.saved_attachments = ids;
        self.emit_command(AppCommand::SaveComposerDraft {
            window_id: self.state.window_id,
            conversation_id: self.drafts.slot,
            text,
            attachments,
            includes_loaded: !self.drafts.loading,
            closing,
        });
        if closing {
            self.drafts.requested = false;
        }
    }

    fn request_composer_draft(&mut self, take_new_chat_draft: bool) {
        if self.state.standalone_quick_ask {
            return;
        }
        self.drafts.request_seq += 1;
        self.drafts.requested = true;
        self.drafts.loading = true;
        self.emit_command(AppCommand::LoadComposerDraft {
            window_id: self.state.window_id,
            conversation_id: self.drafts.slot,
            request_seq: self.drafts.request_seq,
            take_new_chat_draft,
        });
    }

    /// Gives the shown draft back to the engine and empties the composer for another chat.
    fn swap_out_composer_draft(
        &mut self,
        next: Option<ConversationId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_composer_draft(true, cx);
        let left = SetAside {
            prompt_vars: self.active_prompt_vars.take(),
            plain_text: self.plain_text_draft.take(),
            model: self.state.composer_draft_model.take(),
        };
        if left.prompt_vars.is_some() || left.plain_text.is_some() || left.model.is_some() {
            self.drafts.set_aside.insert(self.drafts.slot, left);
        }
        self.enter_draft_slot(next);
        let returned = self.drafts.set_aside.remove(&next).unwrap_or_default();
        self.active_prompt_vars = returned.prompt_vars;
        self.plain_text_draft = returned.plain_text;
        self.state.composer_draft_model = returned.model;
        self.state.composer_attachments.clear();
        self.state.pending_url_fetches.clear();
        self.state.pending_image_conversions.clear();
        self.state.pending_mcp_requests.clear();
        self.state.reset_composer_transients();
        // Drops the undo history too, so that Undo cannot bring this text into the next chat.
        self.replace_composer_text(String::new(), window, cx);
    }

    fn enter_draft_slot(&mut self, slot: Option<ConversationId>) {
        self.drafts.slot = slot;
        if slot.is_none() {
            self.drafts.new_chat = None;
        }
        self.drafts.requested = false;
        self.drafts.loading = false;
        self.drafts.saved_text.clear();
        self.drafts.saved_attachments.clear();
        self.drafts.must_report_all = false;
    }

    /// Empties the composer after the window left its chat without opening another. Edit & Branch
    /// must have ended before, so that the composer holds the draft.
    pub(super) fn leave_chat_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.drafts.slot.is_some() {
            self.swap_out_composer_draft(None, window, cx);
        }
    }

    /// Shows the draft written without a chat, once it is clear that no chat is about to open.
    pub(super) fn show_new_chat_draft_if_idle(&mut self) {
        let idle = self.drafts.slot.is_none()
            && self.state.active_tree.is_none()
            && !self.state.accept_initial_conversation
            && self.state.pending_create_request_id.is_none()
            && !self.waits_for_chat()
            && self.state.pending_sends.is_empty();
        if idle && !self.drafts.requested {
            self.request_composer_draft(false);
        }
    }

    /// Whether a chat is about to load. The chat of the last launch may be gone, and then nothing
    /// ends that wait.
    fn waits_for_chat(&self) -> bool {
        let state = &self.state;
        state.pending_conversation_id.is_some_and(|id| {
            state.initial_conversation_id != Some(id)
                || !state.conversations_loaded
                || state.conversations.iter().any(|c| c.id == id)
        })
    }

    /// The composer as it is now, for files that are still to be read.
    pub(super) fn composer_target(&self) -> ComposerTarget {
        ComposerTarget {
            window_id: self.state.window_id,
            conversation_id: self.drafts.slot,
        }
    }

    /// Returns `true` when `event` brings a file that does not belong into the composer this
    /// window shows now. If the window showed another chat when the file was chosen, the file goes
    /// into the draft of that chat.
    pub(super) fn redirect_late_attachment(&mut self, event: &CoreEvent) -> bool {
        let CoreEvent::ContextAttachmentReady {
            target: Some(target),
            attachment,
            ..
        } = event
        else {
            return false;
        };
        if target.window_id != self.state.window_id {
            return true;
        }
        if self.shows_draft_of(target) {
            return false;
        }
        self.attach_to_draft_of(*target, attachment.clone());
        true
    }

    /// The chat of `target`, which may have been a new one that exists by now.
    fn draft_slot_of(&self, target: &ComposerTarget) -> Option<ConversationId> {
        target.conversation_id.or(self.drafts.new_chat)
    }

    fn shows_draft_of(&self, target: &ComposerTarget) -> bool {
        self.draft_slot_of(target) == self.drafts.slot
    }

    /// Adds a file that was ready only after the window had left the draft it belongs to.
    pub(super) fn attach_to_draft_of(&mut self, target: ComposerTarget, attachment: Attachment) {
        if self.shows_draft_of(&target) {
            // The window has come back to that chat.
            let limits = self.state.active_request_limits();
            let attachments = self.state.draft_attachments_mut();
            match limits.check_new_attachment(attachments, &attachment) {
                Ok(()) => attachments.push(attachment),
                Err(refusal) => self
                    .state
                    .notify_attachment_refused(attachment.name, refusal),
            }
            return;
        }
        self.emit_command(AppCommand::AddDraftAttachment {
            conversation_id: self.draft_slot_of(&target),
            attachment,
        });
    }

    /// Handles the draft side of `event` before the state changes.
    pub(super) fn before_core_event(
        &mut self,
        event: &CoreEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DraftEventContext {
        match event {
            CoreEvent::ConversationLoaded { tree } => {
                let id = tree.conversation().id;
                // A saved Quick Ask answer brings its draft along.
                self.drafts.from_quick_ask.remove(&id);
                return DraftEventContext {
                    loaded: Some(id),
                    picked_by_user: self.state.pending_conversation_id == Some(id)
                        && self.state.initial_conversation_id != Some(id),
                    ..DraftEventContext::default()
                };
            }
            CoreEvent::ConversationCreated { request_id, tree } => {
                let id = tree.conversation().id;
                self.store_quick_ask_draft(id);
                return DraftEventContext {
                    loaded: Some(id),
                    // Not for a first message, which brings what belongs to it.
                    is_new_chat: request_id.is_some()
                        && self.state.pending_create_request_id == *request_id
                        && !self
                            .state
                            .pending_sends
                            .iter()
                            .any(|send| Some(send.request_id) == *request_id),
                    ..DraftEventContext::default()
                };
            }
            CoreEvent::ConversationsLoaded { .. } | CoreEvent::ConversationDeleted { .. } => {
                if let CoreEvent::ConversationDeleted { conversation_id } = event {
                    self.drafts.set_aside.remove(&Some(*conversation_id));
                }
                return DraftEventContext {
                    may_be_idle: true,
                    ..DraftEventContext::default()
                };
            }
            CoreEvent::ComposerDraftLoaded {
                window_id,
                request_seq,
                draft,
            } if *window_id == self.state.window_id
                && *request_seq == self.drafts.request_seq
                && self.drafts.loading =>
            {
                self.drafts.loading = false;
                self.drafts.saved_text.clone_from(&draft.text);
                self.drafts.saved_attachments = attachment_ids(&draft.attachments);
                self.drafts.must_report_all = true;
                self.put_before_draft(draft.clone(), window, cx);
                // Another window may have sent the draft that this model was for.
                self.drop_draft_model_if_composer_empty(cx);
            }
            CoreEvent::SendRejected { conversation_id }
                if self.drafts.sent_to.contains(conversation_id)
                    && self.drafts.slot == Some(*conversation_id) =>
            {
                self.request_composer_draft(false);
            }
            CoreEvent::EditRejected {
                conversation_id,
                target_message_id,
                content,
                attachments,
            } if self.drafts.sent_to.contains(conversation_id) => {
                self.drafts.rejected_edits.insert(
                    *conversation_id,
                    RejectedEdit {
                        target_message_id: *target_message_id,
                        content: content.clone(),
                        attachments: attachments.clone(),
                    },
                );
                if self.drafts.slot == Some(*conversation_id) {
                    self.resume_rejected_edit(window, cx);
                    // The window already shows the branch that was not saved.
                    self.state.pending_conversation_id = Some(*conversation_id);
                    self.emit_command(AppCommand::SelectConversation {
                        conversation_id: *conversation_id,
                    });
                }
            }
            CoreEvent::ConversationCreateFailed {
                request_id: Some(request_id),
                ..
            } => {
                let failed =
                    self.drafts.from_quick_ask.iter().find_map(|(id, draft)| {
                        (draft.request_id == Some(*request_id)).then_some(*id)
                    });
                if let Some(id) = failed {
                    self.return_quick_ask_draft(id, window, cx);
                }
            }
            CoreEvent::QuickAskPromotionFailed {
                conversation_id, ..
            } => self.return_quick_ask_draft(*conversation_id, window, cx),
            _ => {}
        }
        DraftEventContext::default()
    }

    /// Handles the draft side of an event after the state has changed.
    pub(super) fn after_core_event(
        &mut self,
        context: &DraftEventContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.state.active_conversation_id();
        if shown != self.drafts.slot {
            if self.drafts.slot.is_none() && !context.picked_by_user {
                // Text written before any chat was open continues in the chat that opened for it.
                self.release_new_chat_slot();
                self.enter_draft_slot(shown);
                self.drafts.new_chat = shown;
                self.request_composer_draft(context.is_new_chat);
                self.schedule_composer_draft_save(cx);
            } else {
                self.swap_out_composer_draft(shown, window, cx);
                if shown.is_some() {
                    self.request_composer_draft(false);
                }
            }
        } else if self.drafts.loading && context.loaded.is_some() && context.loaded == shown {
            // A window that missed events reloads its chat. The answer may be among them.
            self.request_composer_draft(false);
        }
        if context.loaded.is_some() && context.loaded == shown {
            self.resume_rejected_edit(window, cx);
        }
        if context.may_be_idle {
            self.show_new_chat_draft_if_idle();
        }
    }

    /// Tells the engine that this window's part of the draft without a chat has moved on. What
    /// the composer holds stays there.
    fn release_new_chat_slot(&mut self) {
        let reported = self.drafts.requested
            || !self.drafts.saved_text.is_empty()
            || !self.drafts.saved_attachments.is_empty();
        if reported && !self.state.standalone_quick_ask {
            self.emit_command(AppCommand::SaveComposerDraft {
                window_id: self.state.window_id,
                conversation_id: None,
                text: String::new(),
                attachments: Some(Vec::new()),
                includes_loaded: !self.drafts.loading,
                closing: true,
            });
        }
    }

    /// Remembers text typed into Quick Ask after its question, until the chat that the question
    /// opens exists.
    pub(super) fn keep_quick_ask_draft(
        &mut self,
        conversation_id: ConversationId,
        request_id: Option<u64>,
        text: String,
    ) {
        self.drafts
            .from_quick_ask
            .insert(conversation_id, QuickAskDraft { request_id, text });
    }

    /// Makes text typed into Quick Ask the draft of the chat that its question has opened.
    fn store_quick_ask_draft(&mut self, conversation_id: ConversationId) {
        if let Some(draft) = self.drafts.from_quick_ask.remove(&conversation_id) {
            self.emit_command(AppCommand::SaveComposerDraft {
                window_id: self.state.window_id,
                conversation_id: Some(conversation_id),
                text: draft.text,
                attachments: Some(Vec::new()),
                includes_loaded: true,
                closing: true,
            });
        }
    }

    /// Puts text typed into Quick Ask back there, because no chat was opened for it.
    fn return_quick_ask_draft(
        &mut self,
        conversation_id: ConversationId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.drafts.from_quick_ask.remove(&conversation_id) else {
            return;
        };
        let input = self.ensure_quick_ask_input(window, cx);
        if input.read(cx).value().trim().is_empty() {
            self.state.quick_ask.prompt.clone_from(&draft.text);
            input.update(cx, |input, cx| input.set_value(draft.text, window, cx));
        }
    }

    /// Adds an older draft above whatever the user has written meanwhile.
    fn put_before_draft(
        &mut self,
        draft: UnsentDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if draft.is_empty() || self.state.put_before_stashed_draft(&draft) {
            return;
        }
        let current = UnsentDraft {
            text: self.composer_input.read(cx).value().to_string(),
            attachments: std::mem::take(&mut self.state.composer_attachments),
        };
        let was_empty = current.text.is_empty();
        let joined = draft.followed_by(current);
        self.state.composer_attachments = joined.attachments;
        if was_empty {
            self.replace_composer_text(joined.text, window, cx);
        } else {
            let end = joined.text.len();
            self.replace_composer_text_undoably(joined.text, window, cx);
            self.composer_input
                .update(cx, |s, cx| s.set_selected_range(end..end, cx));
        }
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// Reopens an edit that could not be saved, unless the user is editing something else.
    fn resume_rejected_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(slot) = self.drafts.slot else {
            return;
        };
        if self.state.editing_message_id.is_some() {
            return;
        }
        let Some(edit) = self.drafts.rejected_edits.remove(&slot) else {
            return;
        };
        let draft = self.composer_input.read(cx).value();
        if self
            .state
            .begin_message_edit(edit.target_message_id, &draft)
            .is_some()
        {
            self.state.composer_attachments = edit.attachments;
            self.replace_composer_text(edit.content, window, cx);
        } else {
            // The message is gone, so there is nothing to edit. Keep the text as a draft.
            let draft = UnsentDraft {
                text: edit.content,
                attachments: edit.attachments,
            };
            self.put_before_draft(draft, window, cx);
        }
    }

    /// Records an edit that is on its way to the engine.
    pub(super) fn composer_edit_sent(&mut self, conversation_id: ConversationId) {
        self.drafts.sent_to.insert(conversation_id);
    }
}
