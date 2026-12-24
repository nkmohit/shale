//! Decides which press of an approve or deny key may answer a tool call.

use gpui_kit::{App, Keystroke};

/// Tells whether the key press that is being handled is an auto-repeat of a key that is still held
/// down, or `None` when the platform cannot say.
///
/// macOS needs this. AppKit does not deliver the release of a key while `⌘` is down, but it marks
/// every repeat. GPUI does not pass that mark to action handlers, and this crate does not talk to
/// the platform, so the application installs the probe with [`set_key_repeat_probe`].
pub type KeyRepeatProbe = fn() -> Option<bool>;

struct InstalledKeyRepeatProbe(KeyRepeatProbe);

impl gpui_kit::Global for InstalledKeyRepeatProbe {}

/// Installs the platform's [`KeyRepeatProbe`]. Without one, only the release of a key ends its
/// press.
pub fn set_key_repeat_probe(cx: &mut App, probe: KeyRepeatProbe) {
    cx.set_global(InstalledKeyRepeatProbe(probe));
}

/// Asks the platform whether the current key press is a repeat.
pub(super) fn platform_reports_repeat(cx: &App) -> Option<bool> {
    cx.try_global::<InstalledKeyRepeatProbe>()
        .and_then(|probe| (probe.0)())
}

/// A set of the two keys that answer a tool call together with the shortcut modifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ApprovalKeys {
    enter: bool,
    backspace: bool,
}

impl ApprovalKeys {
    /// Returns the entry of `key`, or `None` when it is not an approve or deny key.
    fn entry(&mut self, key: &str) -> Option<&mut bool> {
        match key {
            "enter" => Some(&mut self.enter),
            "backspace" => Some(&mut self.backspace),
            _ => None,
        }
    }
}

/// Decides which press of an approve or deny key may answer a tool call.
///
/// The rule: the key must be up when the shortcut modifier goes down, and only the first press
/// after that may answer. A key that is held or tapped again could otherwise answer a call that
/// appeared after the press began, for example the next call in the same reply, or a call that
/// waited under an overlay that this press closed.
///
/// The rule needs the real release of the key, because a repeat cannot be recognized by its looks
/// or its timing:
/// - Wayland: GPUI repeats a copy of the first press, so a held key goes on arriving with the
///   modifier after the modifier was released.
/// - X11: `KeyDownEvent::is_held` is always `false`. If GPUI ever lets the release that X11 puts
///   before each repeat through, the repeat follows it directly, without a modifier press between
///   them, so it still does not count as a new press.
/// - macOS: the release is missing while `⌘` is down. There the [`KeyRepeatProbe`] answers.
///
/// A release that no Shale window hears, for example in a file dialog, costs one ignored press.
///
/// All windows share one guard, because a press can also open or activate another window, and the
/// next press or key repeat then arrives there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ApprovalKeyGuard {
    /// Keys that were pressed, with or without the modifier, and not released since.
    down: ApprovalKeys,
    /// Whether the shortcut modifier is down.
    modifier_down: bool,
    /// The keys that were already down when the modifier went down.
    down_before_modifier: ApprovalKeys,
    /// Whether an approve or deny key was pressed since the modifier went down.
    used_since_modifier_press: bool,
    /// Whether the key press being handled may not answer a call.
    press_is_repeat: bool,
    /// Whether the key press being handled comes from an approve or deny key that is still held
    /// down from an earlier press.
    press_is_held: bool,
    /// Whether Enter has done its work and does nothing more until it was released.
    ignores_held_enter: bool,
}

impl gpui_kit::Global for ApprovalKeyGuard {}

impl ApprovalKeyGuard {
    pub(super) fn current(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    /// Changes the shared guard. Views observe it, so an unchanged guard is not stored again.
    pub(super) fn update(cx: &mut App, change: impl FnOnce(&mut Self)) {
        let before = Self::current(cx);
        let mut guard = before;
        change(&mut guard);
        if guard != before {
            cx.set_global(guard);
        }
    }

    /// Records that the shortcut modifier is down or up.
    pub(super) fn set_modifier(&mut self, down: bool) {
        if down != self.modifier_down {
            self.modifier_down = down;
            self.down_before_modifier = self.down;
        } else if down {
            return;
        }
        self.used_since_modifier_press = false;
    }

    /// Records a key press, whatever that press goes on to do. `platform_repeat` is the answer of
    /// the [`KeyRepeatProbe`].
    pub(super) fn press(
        &mut self,
        keystroke: &Keystroke,
        with_modifier: bool,
        platform_repeat: Option<bool>,
    ) {
        if !with_modifier {
            // Input tools can post keys without separate modifier events, so this may be the only
            // sign that the modifier is up.
            self.set_modifier(false);
        }
        self.press_is_repeat = false;
        self.press_is_held = false;
        if keystroke.key != "enter" && !keystroke.is_modifier_key() {
            // Pressing another key ends the key repeat of Enter.
            self.ignores_held_enter = false;
        }
        if let Some(down) = self.down.entry(&keystroke.key) {
            self.press_is_held = platform_repeat.unwrap_or(*down);
            self.ignores_held_enter &= self.press_is_held;
        }
        let mut held_before = if self.modifier_down {
            self.down_before_modifier
        } else {
            // Either an input tool posts no modifier events, or this is a Wayland repeat that
            // still carries the modifier. It says nothing about the modifier key itself.
            self.down
        };
        let Some(held_before) = held_before.entry(&keystroke.key).copied() else {
            return;
        };
        if with_modifier {
            self.press_is_repeat =
                self.used_since_modifier_press || platform_repeat.unwrap_or(held_before);
            self.used_since_modifier_press = true;
        }
        // A platform that marks repeats may never report the release.
        if platform_repeat.is_none()
            && let Some(down) = self.down.entry(&keystroke.key)
        {
            *down = true;
        }
    }

    /// Records the release of a key.
    pub(super) fn release(&mut self, keystroke: &Keystroke) {
        if let Some(down) = self.down.entry(&keystroke.key) {
            *down = false;
        }
    }

    /// Whether the key press being handled may not answer a call, because it repeats an earlier
    /// one.
    pub(super) fn press_is_repeat(&self) -> bool {
        self.press_is_repeat
    }

    /// Whether the key press being handled comes from a key that was not released since an earlier
    /// press.
    pub(super) fn press_is_held(&self) -> bool {
        self.press_is_held
    }

    /// Treats the rest of the key press being handled like a held key, because the press has done
    /// its work.
    pub(super) fn use_up_press(&mut self) {
        self.press_is_held = true;
    }

    /// Makes the current press of Enter the last one that counts until the key is released. For
    /// presses that put something new under the focus, such as running a Command Palette entry.
    pub(super) fn ignore_enter_until_release(&mut self) {
        self.ignores_held_enter = true;
    }

    /// Whether the key press being handled must do nothing at all, see
    /// [`Self::ignore_enter_until_release`]. Enter that is still held would otherwise act on
    /// whatever came into its place, for example send the message that "Edit & Branch" loaded.
    pub(super) fn press_is_swallowed(&self) -> bool {
        self.press_is_held && self.ignores_held_enter
    }

    /// Whether pressing an approve or deny key now, after the modifier unless that is already
    /// down, could answer a call.
    pub(super) fn next_press_can_answer(&self, modifier_down: bool) -> bool {
        self.down == ApprovalKeys::default() && !(modifier_down && self.used_since_modifier_press)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One event as a platform reports it.
    enum Event {
        Modifier(bool),
        /// A press or repeat: the key, whether it carries the modifier, and the repeat mark.
        Press(&'static str, bool, Option<bool>),
        Release(&'static str),
    }
    use Event::{Modifier, Press, Release};

    fn key(name: &str) -> Keystroke {
        Keystroke {
            key: name.into(),
            ..Default::default()
        }
    }

    /// Feeds the events to a new guard and returns, for each press that carries the modifier,
    /// whether it may answer a call.
    fn answers(events: &[Event]) -> Vec<bool> {
        let mut guard = ApprovalKeyGuard::default();
        let mut answers = Vec::new();
        for event in events {
            match event {
                Modifier(down) => guard.set_modifier(*down),
                Press(name, with_modifier, repeat) => {
                    guard.press(&key(name), *with_modifier, *repeat);
                    if *with_modifier {
                        answers.push(!guard.press_is_repeat());
                    }
                }
                Release(name) => guard.release(&key(name)),
            }
        }
        answers
    }

    #[test]
    fn wayland_repeats_keep_the_modifier_after_its_release() {
        for name in ["enter", "backspace"] {
            assert_eq!(
                answers(&[
                    Modifier(true),
                    Press(name, true, None),
                    Press(name, true, None),
                    Modifier(false),
                    Press(name, true, None),
                    Press(name, true, None),
                    // Tapping the modifier does not turn the held key into a new press.
                    Modifier(true),
                    Press(name, true, None),
                    Modifier(false),
                    Press(name, true, None),
                    Release(name),
                    Modifier(true),
                    Press(name, true, None),
                ]),
                [true, false, false, false, false, false, true],
                "{name}"
            );
        }
    }

    #[test]
    fn x11_and_windows_repeats_follow_the_modifier() {
        assert_eq!(
            answers(&[
                Modifier(true),
                Press("enter", true, None),
                Press("enter", true, None),
                Modifier(false),
                Press("enter", false, None),
                Modifier(true),
                Press("enter", true, None),
                Release("enter"),
                Modifier(false),
                Modifier(true),
                Press("enter", true, None),
            ]),
            [true, false, false, true]
        );
    }

    #[test]
    fn x11_release_in_front_of_a_repeat_does_not_start_a_new_press() {
        assert_eq!(
            answers(&[
                Modifier(true),
                Press("enter", true, None),
                Release("enter"),
                Press("enter", true, None),
                Modifier(false),
                Release("enter"),
                Press("enter", false, None),
                Modifier(true),
                Release("enter"),
                Press("enter", true, None),
            ]),
            [true, false, false]
        );
    }

    #[test]
    fn macos_reports_repeats_but_not_the_release() {
        assert_eq!(
            answers(&[
                Modifier(true),
                Press("enter", true, Some(false)),
                Press("enter", true, Some(true)),
                // The key stays down while the modifier is tapped.
                Modifier(false),
                Modifier(true),
                Press("enter", true, Some(true)),
                Modifier(false),
                // The key was released under the modifier, so its release was never reported.
                Modifier(true),
                Press("enter", true, Some(false)),
                Modifier(false),
                Modifier(true),
                Press("backspace", true, Some(false)),
            ]),
            [true, false, false, true, true]
        );
    }

    #[test]
    fn a_plain_key_held_before_the_modifier_does_not_answer() {
        assert_eq!(
            answers(&[
                Press("enter", false, None),
                Modifier(true),
                Press("enter", true, None),
                Release("enter"),
                Modifier(false),
                Modifier(true),
                Press("enter", true, None),
            ]),
            [false, true]
        );
    }

    #[test]
    fn enter_held_after_a_palette_entry_is_swallowed_until_it_is_released() {
        let mut guard = ApprovalKeyGuard::default();
        guard.set_modifier(true);
        guard.press(&key("enter"), true, None);
        guard.ignore_enter_until_release();
        assert!(!guard.press_is_swallowed());
        // The repeats go on with and without the modifier.
        for with_modifier in [true, false, true] {
            guard.set_modifier(with_modifier);
            guard.press(&key("enter"), with_modifier, None);
            assert!(guard.press_is_swallowed());
        }
        guard.release(&key("enter"));
        guard.press(&key("enter"), false, None);
        assert!(!guard.press_is_swallowed());

        // A release that nobody heard does not block Enter once the user types something else.
        guard.ignore_enter_until_release();
        guard.press(&key("a"), false, None);
        guard.press(&key("enter"), false, None);
        assert!(!guard.press_is_swallowed());
    }

    #[test]
    fn hints_wait_for_the_release_of_the_key_and_the_modifier() {
        let mut guard = ApprovalKeyGuard::default();
        assert!(guard.next_press_can_answer(false));
        guard.set_modifier(true);
        assert!(guard.next_press_can_answer(true));
        guard.press(&key("enter"), true, None);
        guard.set_modifier(false);
        assert!(!guard.next_press_can_answer(false));
        guard.release(&key("enter"));
        assert!(guard.next_press_can_answer(false));
    }
}
