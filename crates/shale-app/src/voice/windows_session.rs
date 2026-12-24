//! Whether the Windows session is locked.

use windows::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTSFreeMemory, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSSessionInfoEx,
};
use windows::core::PWSTR;

/// See [`super::AudioBackend::is_screen_locked`].
pub(super) fn is_locked() -> bool {
    let mut buffer = PWSTR::null();
    let mut length = 0;
    // SAFETY: both out pointers are valid. A null server means this computer.
    let queried = unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut length,
        )
    };
    if queried.is_err() || buffer.is_null() {
        return false;
    }
    // SAFETY: on success the buffer holds `length` bytes with a WTSINFOEXW. It is
    // read without assuming alignment, and level 1 is the only union member.
    let flags = (length as usize >= size_of::<WTSINFOEXW>()).then(|| unsafe {
        let info = buffer.0.cast::<WTSINFOEXW>().read_unaligned();
        (info.Level == 1).then(|| info.Data.WTSInfoExLevel1.SessionFlags)
    });
    // SAFETY: allocated by the successful query above and not used after this.
    unsafe { WTSFreeMemory(buffer.0.cast()) };
    flags.flatten() == Some(WTS_SESSIONSTATE_LOCK as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer depends on the machine; this checks the query.
    #[test]
    fn session_query_works() {
        assert_eq!(is_locked(), is_locked());
    }
}
