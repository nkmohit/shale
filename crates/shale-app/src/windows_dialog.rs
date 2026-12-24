//! A message box for a startup problem that the user can fix and retry.

/// Shows `message` with "Retry" and "Cancel", and returns whether to try again.
///
/// Release builds on Windows have no console, so without this a start that is
/// refused would look as if nothing had happened. Returns `false` at once on
/// other platforms, where the caller prints the message.
pub(crate) fn ask_to_retry(message: &str) -> bool {
    #[cfg(windows)]
    {
        win32::ask_to_retry(message)
    }
    #[cfg(not(windows))]
    {
        let _ = message;
        false
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    const MB_RETRYCANCEL: u32 = 0x5;
    const MB_ICONWARNING: u32 = 0x30;
    const MB_SETFOREGROUND: u32 = 0x1_0000;
    const IDRETRY: i32 = 4;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(
            owner: *mut c_void,
            text: *const u16,
            caption: *const u16,
            style: u32,
        ) -> i32;
    }

    pub(super) fn ask_to_retry(message: &str) -> bool {
        let wide = |text: &str| -> Vec<u16> {
            // An embedded NUL would only cut the text short.
            text.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let (text, caption) = (wide(message), wide("Shale"));
        // SAFETY: both strings are NUL-terminated and outlive the call, and a null
        // owner is allowed.
        let answer = unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_RETRYCANCEL | MB_ICONWARNING | MB_SETFOREGROUND,
            )
        };
        answer == IDRETRY
    }
}
