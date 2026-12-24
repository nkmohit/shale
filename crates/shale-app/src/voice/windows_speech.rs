//! Read-aloud through the Windows Speech API (SAPI).

use tokio_util::sync::CancellationToken;
use windows::Win32::Media::Speech::{
    ISpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK, SPRS_DONE, SPVOICESTATUS, SpVoice,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{HSTRING, PCWSTR};

use super::{AudioError, STOP_POLL_INTERVAL};

/// Balances a successful `CoInitializeEx` on the same thread.
struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: created only after CoInitializeEx succeeded on this thread.
        unsafe { CoUninitialize() };
    }
}

fn speech_error(err: windows::core::Error) -> AudioError {
    AudioError::new(format!("Windows speech failed: {}", err.message()))
}

/// Speaks `text` with the default voice, blocking until it ends or `stop` fires.
pub(super) fn speak(text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
    // SAFETY: initializes COM for this thread. `RPC_E_CHANGED_MODE` means it is
    // already initialized differently, which SAPI supports, and must not be
    // balanced with CoUninitialize.
    let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .is_ok()
        // Not `then_some`: that would build the guard, and so drop it, after a failure too.
        .then(|| ComGuard);
    // SAFETY: standard activation of the in-process SpVoice class. The voice is
    // declared after the COM guard, so it is released first.
    let voice: ISpVoice =
        unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_ALL) }.map_err(speech_error)?;

    let text = HSTRING::from(text);
    let flags = (SPF_ASYNC.0 | SPF_IS_NOT_XML.0) as u32;
    // SAFETY: `text` is a valid NUL-terminated string; SAPI copies it for
    // asynchronous speech.
    unsafe { voice.Speak(&text, flags, None) }.map_err(speech_error)?;

    loop {
        if stop.is_cancelled() {
            // SAFETY: a null string with the purge flag only clears the queue.
            unsafe { voice.Speak(PCWSTR::null(), SPF_PURGEBEFORESPEAK.0 as u32, None) }
                .map_err(speech_error)?;
            return Ok(());
        }
        let mut status = SPVOICESTATUS::default();
        // SAFETY: `status` is writable and the bookmark pointer may be null.
        unsafe { voice.GetStatus(&mut status, std::ptr::null_mut()) }.map_err(speech_error)?;
        if status.dwRunningState == SPRS_DONE.0 as u32 {
            return Ok(());
        }
        std::thread::sleep(STOP_POLL_INTERVAL);
    }
}
