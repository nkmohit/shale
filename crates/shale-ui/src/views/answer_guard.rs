//! Decides whether a click or key press may answer the question on a card.
//!
//! A server chooses when its questions appear, so the next one can take the
//! place of the one the user is answering. The rule: a card takes no answer
//! until it was on screen for [`ANSWER_DELAY`], and only from a press that both
//! began and ended on this card. A key that is held down began its press
//! earlier, so its repeats never count as a new one.

use std::time::Duration;

use gpui_kit::{ClickEvent, ScrollHandle, Task};
use shale_core::ElicitationId;

/// How long a question must be on screen before it takes an answer.
pub(super) const ANSWER_DELAY: Duration = Duration::from_millis(500);

/// The question on screen and what is known about the user's way to an answer.
/// A new question starts with a new value, so nothing carries over.
pub(super) struct ShownElicitation {
    pub(super) id: ElicitationId,
    /// The question was on screen for [`ANSWER_DELAY`].
    pub(super) ready: bool,
    pub(super) timer: Option<Task<()>>,
    /// A mouse press began on this card while it was ready.
    mouse_press: bool,
    /// Whether any mouse press began on this card yet.
    was_pressed: bool,
    /// A fresh Enter or Space press began on this card while it was ready.
    key_press: bool,
    pub(super) body_scroll: ScrollHandle,
    pub(super) address_scroll: ScrollHandle,
    /// The part with the address and the warnings is completely visible.
    pub(super) footer_visible: bool,
    /// The user has seen the end of the scrolling part.
    pub(super) body_seen: bool,
    /// The user has seen the end of the address.
    pub(super) address_seen: bool,
}

impl ShownElicitation {
    pub(super) fn new(id: ElicitationId) -> Self {
        Self {
            id,
            ready: false,
            timer: None,
            mouse_press: false,
            was_pressed: false,
            key_press: false,
            body_scroll: ScrollHandle::new(),
            address_scroll: ScrollHandle::new(),
            footer_visible: false,
            body_seen: false,
            address_seen: false,
        }
    }

    /// Something covers the card, so its time on screen starts again.
    pub(super) fn cover(&mut self) {
        self.ready = false;
        self.timer = None;
        self.mouse_press = false;
        self.key_press = false;
    }

    /// Records a mouse press on the card. The later presses of a double click
    /// that began on another card do not count, however slow they are.
    pub(super) fn mouse_down(&mut self, click_count: usize) {
        self.mouse_press = self.ready && (click_count <= 1 || self.was_pressed);
        self.was_pressed = true;
    }

    /// Records a press of Enter or Space. `began_here` is false when the key was
    /// already down or the focus is elsewhere.
    pub(super) fn key_down(&mut self, began_here: bool) {
        self.key_press = began_here && self.ready;
    }

    /// Whether this click may answer. Each press counts once.
    pub(super) fn take_click(&mut self, event: &ClickEvent) -> bool {
        match event {
            ClickEvent::Mouse(_) => std::mem::take(&mut self.mouse_press),
            ClickEvent::Keyboard(_) => self.take_key_press(),
            // A tap is reported as a whole, and too quickly to span two cards.
            ClickEvent::Touch(_) => self.ready,
        }
    }

    /// Whether the key press that is being handled may answer.
    pub(super) fn take_key_press(&mut self) -> bool {
        std::mem::take(&mut self.key_press)
    }
}

/// Tells a new press of Enter or Space from the repeats of a held key.
///
/// Only macOS marks repeats, and GPUI passes that mark on only for keys without
/// a shortcut. So a press counts as new if the key was released before it. With
/// the shortcut modifier it must also be the first since the modifier went down.
#[derive(Debug, Default)]
pub(super) struct AnswerKeys {
    enter_down: bool,
    space_down: bool,
    modifier_down: bool,
    /// A tracked key was pressed since the modifier went down.
    used_since_modifier: bool,
}

impl AnswerKeys {
    fn down(&mut self, key: &str) -> Option<&mut bool> {
        match key {
            "enter" => Some(&mut self.enter_down),
            "space" => Some(&mut self.space_down),
            _ => None,
        }
    }

    /// Records that the shortcut modifier is down or up.
    pub(super) fn set_modifier(&mut self, down: bool) {
        if down == self.modifier_down {
            return;
        }
        self.modifier_down = down;
        self.used_since_modifier = false;
        if !down && cfg!(target_os = "macos") {
            // AppKit does not report the release of a key while `⌘` is down. If
            // it is still held, its next repeat is marked, see `mark_held`.
            self.enter_down = false;
            self.space_down = false;
        }
    }

    /// Records a key press. Returns whether it is a new press of Enter or
    /// Space, or `None` for other keys.
    pub(super) fn press(&mut self, key: &str, with_modifier: bool) -> Option<bool> {
        if !with_modifier {
            // Input tools can post keys without separate modifier events.
            self.set_modifier(false);
        }
        // Without modifier events, only the release of the key can tell.
        let with_modifier = with_modifier && self.modifier_down;
        let used = with_modifier && self.used_since_modifier;
        let down = self.down(key)?;
        let new = !std::mem::replace(down, true) && !used;
        self.used_since_modifier |= with_modifier;
        Some(new)
    }

    pub(super) fn release(&mut self, key: &str) {
        if let Some(down) = self.down(key) {
            *down = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_press_of_a_held_key_is_new() {
        for key in ["enter", "space"] {
            let mut keys = AnswerKeys::default();
            assert_eq!(keys.press(key, false), Some(true));
            assert_eq!(keys.press(key, false), Some(false));
            keys.release(key);
            assert_eq!(keys.press(key, false), Some(true));
        }
        assert_eq!(AnswerKeys::default().press("a", false), None);
    }

    #[test]
    fn a_shortcut_needs_a_new_press_after_its_modifier() {
        let mut keys = AnswerKeys::default();
        // Held since before the modifier went down.
        keys.press("enter", false);
        keys.set_modifier(true);
        assert_eq!(keys.press("enter", true), Some(false));

        let mut keys = AnswerKeys::default();
        keys.set_modifier(true);
        assert_eq!(keys.press("enter", true), Some(true));
        assert_eq!(keys.press("enter", true), Some(false));
        // The release is not always reported while the modifier is down.
        keys.set_modifier(false);
        keys.release("enter");
        keys.set_modifier(true);
        assert_eq!(keys.press("enter", true), Some(true));
    }

    #[test]
    fn a_press_counts_only_once_the_card_is_ready() {
        let mut card = ShownElicitation::new(ElicitationId::new());
        card.mouse_down(1);
        card.key_down(true);
        // Becoming ready does not turn an earlier press into an answer.
        card.ready = true;
        assert!(!card.take_click(&ClickEvent::Mouse(Default::default())));
        assert!(!card.take_key_press());

        card.mouse_down(1);
        assert!(card.take_click(&ClickEvent::Mouse(Default::default())));
        assert!(!card.take_click(&ClickEvent::Mouse(Default::default())));
    }

    #[test]
    fn a_slow_double_click_does_not_reach_the_next_card() {
        let mut card = ShownElicitation::new(ElicitationId::new());
        card.ready = true;
        card.mouse_down(2);
        assert!(!card.take_click(&ClickEvent::Mouse(Default::default())));
    }
}
