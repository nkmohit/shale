//! Thumbs up and down with an optional note, for chat replies and Arena columns.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{IconName, Selectable as _, Sizable as _, h_flex};
use gpui_kit::{
    App, Context, Div, ElementId, Entity, FocusHandle, Focusable as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window, div, px,
};
use shale_core::{AppCommand, RatedReply, ReplyRating, Thumb};

use crate::state::{AppMode, RatingNoteEditor};
use crate::views::{ShaleRootView, keyed_focus_handle};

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
        if current.as_ref().is_some_and(|rating| rating.thumb == thumb) {
            self.emit_command(AppCommand::RateReply {
                reply,
                rating: None,
            });
            return;
        }
        let rating = ReplyRating {
            thumb,
            note: current.and_then(|rating| rating.note),
        };
        self.emit_command(AppCommand::RateReply {
            reply,
            rating: Some(rating.clone()),
        });
        if thumb == Thumb::Down {
            self.open_rating_note(reply, &rating, window, cx);
        }
    }

    pub(crate) fn open_rating_note(
        &mut self,
        reply: RatedReply,
        rating: &ReplyRating,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    /// Closes the note field without saving.
    pub(crate) fn close_rating_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.state.rating_note_editor.take() {
            self.remeasure_rated_row(editor.reply, cx);
            self.focus_handle.focus(window, cx);
            cx.notify();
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
    pub(crate) fn last_rateable_reply(&self) -> Option<RatedReply> {
        if self.state.mode != AppMode::Chat {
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
