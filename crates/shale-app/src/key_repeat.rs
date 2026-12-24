//! Tells the UI whether a key press on macOS is an auto-repeat.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSEventType};

/// Returns whether the key press that AppKit is delivering is an auto-repeat, or `None` when
/// AppKit is not delivering a key press.
///
/// See [`shale_ui::KeyRepeatProbe`] for why the UI needs this.
pub fn current_key_press_is_repeat() -> Option<bool> {
    let event = NSApplication::sharedApplication(MainThreadMarker::new()?).currentEvent()?;
    // AppKit raises an exception when `isARepeat` is sent to any other kind of event.
    (event.r#type() == NSEventType::KeyDown).then(|| event.isARepeat())
}
