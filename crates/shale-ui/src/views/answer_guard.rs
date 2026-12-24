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

/// Tells a new press of Enter or Space, the keys that activate a button, from
/// the repeats of a held key.
///
/// The rule is the one of [`super::approval_keys::ApprovalKeyGuard`], which
/// covers presses with the shortcut modifier: a press is new if the platform
/// says so, or else if the key was released before it. All windows share this,
/// because a held key goes on in a window that opens or becomes active.
#[derive(Debug, Default)]
pub(super) struct ActivationKeys {
    enter_down: bool,
    space_down: bool,
}

impl gpui_kit::Global for ActivationKeys {}

impl ActivationKeys {
    fn down(&mut self, key: &str) -> Option<&mut bool> {
        match key {
            "enter" => Some(&mut self.enter_down),
            "space" => Some(&mut self.space_down),
            _ => None,
        }
    }

    /// Records a key press. Returns whether it is a new press of Enter or
    /// Space, or `None` for other keys. `platform_repeat` is the answer of the
    /// [`super::KeyRepeatProbe`].
    pub(super) fn press(&mut self, key: &str, platform_repeat: Option<bool>) -> Option<bool> {
        let down = self.down(key)?;
        match platform_repeat {
            // A platform that marks repeats may never report the release.
            Some(repeat) => Some(!repeat),
            None => Some(!std::mem::replace(down, true)),
        }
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
            let mut keys = ActivationKeys::default();
            assert_eq!(keys.press(key, None), Some(true));
            assert_eq!(keys.press(key, None), Some(false));
            keys.release(key);
            assert_eq!(keys.press(key, None), Some(true));
        }
        assert_eq!(ActivationKeys::default().press("a", None), None);
    }

    #[test]
    fn the_mark_of_the_platform_decides_when_there_is_one() {
        let mut keys = ActivationKeys::default();
        assert_eq!(keys.press("enter", Some(false)), Some(true));
        assert_eq!(keys.press("enter", Some(true)), Some(false));
        // The release was not reported, as on macOS while `⌘` is down.
        assert_eq!(keys.press("enter", Some(false)), Some(true));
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
