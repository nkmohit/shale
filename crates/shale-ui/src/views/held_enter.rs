//! Keeps a held Enter key from acting in the place it moved the focus to.

use gpui_kit::{App, FocusHandle, Window, WindowId};

/// The last press of Enter.
///
/// The rule: an Enter key that went down before the focus moved does nothing in the new place
/// until it was released. Choosing a chat with Enter moves the focus to the composer, where the
/// repeats of the same press would send the unfinished draft of that chat.
///
/// [`ApprovalKeyGuard`](super::approval_keys::ApprovalKeyGuard) tells repeats from new presses.
/// This only adds where the press began. All windows share it, because Enter can also open or
/// activate another window, and the repeats then arrive there.
#[derive(Default)]
pub(super) struct EnterPress {
    /// The window and its focus when the key went down.
    began_at: Option<(WindowId, Option<FocusHandle>)>,
    is_ignored: bool,
}

impl gpui_kit::Global for EnterPress {}

impl EnterPress {
    /// Records a press of Enter, or a repeat of it, and returns whether it must be ignored.
    pub(super) fn record(is_repeat: bool, window: &Window, cx: &mut App) -> bool {
        let place = (window.window_handle().window_id(), window.focused(cx));
        let press = cx.default_global::<Self>();
        if is_repeat {
            // A repeat whose beginning is unknown began outside of Shale's windows.
            press.is_ignored = press.began_at.as_ref() != Some(&place);
        } else {
            press.began_at = Some(place);
            press.is_ignored = false;
        }
        press.is_ignored
    }

    /// Whether the press of Enter that is being handled must be ignored.
    pub(super) fn is_ignored(cx: &App) -> bool {
        cx.try_global::<Self>()
            .is_some_and(|press| press.is_ignored)
    }
}
