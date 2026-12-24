//! Whether the macOS session is locked.

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::NSObject;
use objc2_foundation::NSString;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    /// Returns an owned `CFDictionary`, or null without a window server session.
    fn CGSessionCopyCurrentDictionary() -> *mut NSObject;
}

/// Set while the lock screen is shown. Apple does not document this key, but
/// browsers have relied on it for many years. Without it the answer is "unlocked".
const LOCKED_KEY: &str = "CGSSessionScreenIsLocked";

/// `kCGSessionOnConsoleKey`: false after switching to another user.
const ON_CONSOLE_KEY: &str = "kCGSSessionOnConsoleKey";

fn flag(session: &NSObject, key: &str) -> Option<bool> {
    let key = NSString::from_str(key);
    // SAFETY: a CFDictionary is an NSDictionary, whose `objectForKey:` returns an
    // autoreleased object or nil.
    let value: Option<Retained<NSObject>> = unsafe { msg_send![session, objectForKey: &*key] };
    // SAFETY: both keys hold a CFBoolean or CFNumber, which are NSNumbers.
    value.map(|value| unsafe { msg_send![&*value, boolValue] })
}

/// See [`super::AudioBackend::is_screen_locked`]. May be called on any thread.
pub(super) fn is_locked() -> bool {
    autoreleasepool(|_| {
        // SAFETY: takes no arguments. The result is null or a reference that the
        // caller owns, which `from_raw` takes over.
        let session = unsafe { Retained::from_raw(CGSessionCopyCurrentDictionary()) };
        session.is_some_and(|session| {
            flag(&session, LOCKED_KEY) == Some(true)
                || flag(&session, ON_CONSOLE_KEY) == Some(false)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer depends on the machine; this checks the bindings.
    #[test]
    fn session_bindings_resolve() {
        assert_eq!(is_locked(), is_locked());
    }
}
