//! Thumbs up and down with an optional note, for chat replies and Arena columns.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{IconName, Root, Selectable as _, Sizable as _, h_flex};
use gpui_kit::{
    App, Context, Div, ElementId, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, Styled as _, Window, div, px,
};
use shale_core::{AppCommand, RatedReply, ReplyRating, Thumb};

use crate::state::{AppMode, RatingNoteEditor};
use crate::views::{MIN_POINTER_TARGET, ShaleRootView, keyed_focus_handle};

/// Focus handles of the three rating buttons of one reply.
///
/// Chat hides the actions of older replies until the pointer is over them, so the row
/// needs to know when the keyboard is on one of these buttons.
pub(crate) struct RatingFocus {
    up: FocusHandle,
    down: FocusHandle,
    note: FocusHandle,
}

impl RatingFocus {
    /// `prefix` must be unique among the replies on screen.
    pub(crate) fn new(prefix: &str, window: &mut Window, cx: &mut App) -> Self {
        let mut handle = |button: &str| {
            let id = SharedString::from(format!("focus-{prefix}-{button}"));
            keyed_focus_handle(ElementId::from(id), window, cx)
        };
        Self {
            up: handle("up"),
            down: handle("down"),
            note: handle("note"),
        }
    }

    pub(crate) fn is_focused(&self, window: &Window) -> bool {
        [&self.up, &self.down, &self.note]
            .iter()
            .any(|handle| handle.is_focused(window))
    }

    /// Moves the focus from the note button to the thumbs up. For a reply without a
    /// rating, which has no note button: a focus on a control that is gone would stop
    /// every keyboard shortcut.
    pub(crate) fn leave_note_button(&self, window: &Window, cx: &mut App) {
        if self.note.is_focused(window) {
            let up = self.up.clone();
            window.defer(cx, move |window, cx| window.focus(&up, cx));
        }
    }
}

/// Renders the two thumbs and, once the reply is rated, the button for its note.
pub(crate) fn render_rating_buttons(
    view: &Entity<ShaleRootView>,
    prefix: &str,
    reply: RatedReply,
    rating: Option<&ReplyRating>,
    focus: &RatingFocus,
) -> Div {
    let thumb_button = |thumb: Thumb| {
        let (id, icon, name, focus) = match thumb {
            Thumb::Up => ("up", IconName::ThumbsUp, "Good reply", &focus.up),
            Thumb::Down => ("down", IconName::ThumbsDown, "Bad reply", &focus.down),
        };
        let chosen = rating.is_some_and(|rating| rating.thumb == thumb);
        let view = view.clone();
        Button::new(SharedString::from(format!("{prefix}-{id}")))
            .ghost()
            .xsmall()
            .min_w(MIN_POINTER_TARGET)
            .min_h(MIN_POINTER_TARGET)
            .icon(icon)
            .track_focus(focus)
            .selected(chosen)
            .toggled(chosen)
            .accessibility_label(name)
            .tooltip(if chosen { "Take back rating" } else { name })
            .on_click(move |_, window, cx| {
                view.update(cx, |this, cx| this.toggle_rating(reply, thumb, window, cx));
            })
    };
    let note_button = rating.map(|rating| {
        let (label, tooltip) = match &rating.note {
            Some(note) => ("Edit note", SharedString::from(note.clone())),
            None => ("Add note", "Add a note to this rating".into()),
        };
        let view = view.clone();
        Button::new(SharedString::from(format!("{prefix}-note")))
            .ghost()
            .xsmall()
            .label(label)
            .track_focus(&focus.note)
            .tooltip(tooltip)
            .on_click(move |_, window, cx| {
                view.update(cx, |this, cx| {
                    if let Some(rating) = this.state.rating(reply).cloned() {
                        this.open_rating_note(reply, &rating, window, cx);
                    }
                });
            })
    });
    h_flex()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0()
        .child(thumb_button(Thumb::Up))
        .child(thumb_button(Thumb::Down))
        .children(note_button)
}

/// Renders the note field if it is open for `reply`.
pub(crate) fn render_rating_note(
    view: &Entity<ShaleRootView>,
    root: &ShaleRootView,
    reply: RatedReply,
) -> Option<impl IntoElement + use<>> {
    root.state
        .rating_note_editor
        .filter(|editor| editor.reply == reply)?;
    let view_save = view.clone();
    let view_cancel = view.clone();
    Some(
        h_flex()
            .track_focus(&root.rating_note_focus)
            .w_full()
            .min_w_0()
            .p(px(6.))
            .gap(px(4.))
            .items_center()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&root.rating_note_input)
                        .id("rating-note-input")
                        .small()
                        .aria_label("Note for this rating (optional)"),
                ),
            )
            .child(
                Button::new("rating-note-save")
                    .outline()
                    .xsmall()
                    .label("Save note")
                    .on_click(move |_, window, cx| {
                        view_save.update(cx, |this, cx| this.save_rating_note(window, cx));
                    }),
            )
            .child(
                Button::new("rating-note-cancel")
                    .ghost()
                    .xsmall()
                    .label("Cancel")
                    .on_click(move |_, window, cx| {
                        view_cancel.update(cx, |this, cx| this.close_rating_note(window, cx));
                    }),
            ),
    )
}

/// Saves the rating note that is being written in any window. Call before the
/// application quits, because its windows then go away without being closed.
pub fn save_open_rating_notes(cx: &mut App) {
    for window in cx.windows() {
        // A window that is just being updated or closed cannot be reached and is skipped.
        let _ = window.update(cx, |root, _, cx| {
            let view = root.downcast::<Root>().ok().and_then(|root| {
                root.read(cx)
                    .view()
                    .clone()
                    .downcast::<ShaleRootView>()
                    .ok()
            });
            if let Some(view) = view {
                view.update(cx, |view, cx| view.save_rating_draft(cx));
            }
        });
    }
}

impl ShaleRootView {
    /// Gives `reply` this thumb, or takes the rating back if it already has it. A new
    /// thumbs down also opens the note field.
    ///
    /// The buttons change when the engine confirms the write, in every window at once.
    pub(crate) fn toggle_rating(
        &mut self,
        reply: RatedReply,
        thumb: Thumb,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.state.rating(reply).cloned();
        let note_is_open = self
            .state
            .rating_note_editor
            .is_some_and(|editor| editor.reply == reply);
        if current.as_ref().is_some_and(|rating| rating.thumb == thumb) {
            if note_is_open {
                // Closed right away, so that leaving the field cannot rate the reply again.
                self.close_rating_note(window, cx);
            }
            self.emit_command(AppCommand::RateReply {
                reply,
                rating: None,
            });
            return;
        }
        let rating = if note_is_open {
            // Keep what has been typed so far together with the new verdict.
            let rating = ReplyRating::new(thumb, Some(&self.rating_note_input.read(cx).value()));
            self.state.rating_note_editor = Some(RatingNoteEditor { reply, thumb });
            self.saved_rating_note.clone_from(&rating.note);
            rating
        } else {
            ReplyRating {
                thumb,
                note: current.and_then(|rating| rating.note),
            }
        };
        self.emit_command(AppCommand::RateReply {
            reply,
            rating: Some(rating.clone()),
        });
        if thumb == Thumb::Down {
            self.open_rating_note(reply, &rating, window, cx);
        }
    }

    /// Opens the note field of `reply`. Text typed for another reply is saved first.
    pub(crate) fn open_rating_note(
        &mut self,
        reply: RatedReply,
        rating: &ReplyRating,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .state
            .rating_note_editor
            .is_some_and(|editor| editor.reply == reply)
        {
            self.rating_note_input
                .update(cx, |input, cx| input.focus(window, cx));
            return;
        }
        self.save_rating_draft(cx);
        self.saved_rating_note.clone_from(&rating.note);
        let previous = self.state.rating_note_editor.replace(RatingNoteEditor {
            reply,
            thumb: rating.thumb,
        });
        let note = rating.note.clone().unwrap_or_default();
        self.rating_note_input.update(cx, |input, cx| {
            input.set_value(note, window, cx);
            input.focus(window, cx);
        });
        for editor in previous
            .iter()
            .chain(&self.state.rating_note_editor.clone())
        {
            self.remeasure_rated_row(editor.reply, cx);
        }
        cx.notify();
    }

    /// Saves the note in the open field. An empty field removes the note and keeps the
    /// rating.
    pub(crate) fn save_rating_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.state.rating_note_editor else {
            return;
        };
        let note = self.rating_note_input.read(cx).value();
        self.emit_command(AppCommand::RateReply {
            reply: editor.reply,
            rating: Some(ReplyRating::new(editor.thumb, Some(note.as_ref()))),
        });
        self.close_rating_note(window, cx);
    }

    /// Saves the text of the open note field if it has changed since it was loaded or
    /// last saved. The field stays open.
    pub(crate) fn save_rating_draft(&mut self, cx: &App) {
        let Some(editor) = self.state.rating_note_editor else {
            return;
        };
        let text = self.rating_note_input.read(cx).value();
        let rating = ReplyRating::new(editor.thumb, Some(text.as_ref()));
        if rating.note == self.saved_rating_note {
            return;
        }
        self.saved_rating_note.clone_from(&rating.note);
        self.emit_command(AppCommand::RateReply {
            reply: editor.reply,
            rating: Some(rating),
        });
    }

    /// Closes the note field without saving.
    pub(crate) fn close_rating_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.state.rating_note_editor.take() {
            self.remeasure_rated_row(editor.reply, cx);
            self.release_rating_note_focus(window, cx);
            cx.notify();
        }
    }

    /// Saves and closes the note field if this window no longer shows its reply.
    pub(crate) fn close_hidden_rating_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .state
            .rating_note_editor
            .is_some_and(|editor| !self.state.shows_reply(editor.reply))
        {
            self.save_rating_draft(cx);
            self.close_rating_note(window, cx);
        }
    }

    /// Moves the focus from the note field, which is about to go away, to the window.
    /// No shortcut works while the focus is on a control that no longer exists.
    pub(crate) fn release_rating_note_focus(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = self.rating_note_input.read(cx).focus_handle(cx);
        if input.is_focused(window) || self.rating_note_focus.contains_focused(window, cx) {
            self.focus_handle.focus(window, cx);
        }
        // Closing Quick Ask must not give the focus back to the removed field either.
        if self.quick_ask_previous_focus.as_ref() == Some(&input) {
            self.quick_ask_previous_focus = None;
        }
    }

    pub(crate) fn is_rating_note_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        self.state.rating_note_editor.is_some()
            && self
                .rating_note_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
    }

    fn remeasure_rated_row(&mut self, reply: RatedReply, cx: &mut Context<Self>) {
        if let Some(row_ix) = self.state.rated_row(reply) {
            self.scroller
                .update(cx, |s, cx| s.remeasure_items(row_ix..row_ix + 1, cx));
        }
    }

    /// The newest reply on the open branch that can be rated, for the command palette.
    ///
    /// `None` while Quick Ask covers the chat: the last reply the user sees is then the
    /// Quick Ask answer, which cannot be rated.
    pub(crate) fn last_rateable_reply(&self) -> Option<RatedReply> {
        if self.state.mode != AppMode::Chat || self.state.quick_ask_open {
            return None;
        }
        let conversation_id = self.state.active_tree.as_ref()?.conversation().id;
        let messages = self.state.active_messages();
        let message = messages
            .iter()
            .rev()
            .find(|message| message.can_be_rated())?;
        Some(RatedReply::Message {
            conversation_id,
            message_id: message.id,
        })
    }

    /// Rates the newest reply and brings it into view.
    pub(crate) fn rate_last_reply(
        &mut self,
        thumb: Thumb,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(reply) = self.last_rateable_reply() else {
            return;
        };
        self.toggle_rating(reply, thumb, window, cx);
        if let Some(row_ix) = self.state.rated_row(reply) {
            let is_last = row_ix + 1 == self.state.active_message_count();
            self.scroller.update(cx, |s, cx| {
                if is_last {
                    s.scroll_to_end(cx);
                } else {
                    s.scroll_to_item(row_ix, cx);
                }
            });
        }
    }
}
