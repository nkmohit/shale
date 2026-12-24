//! Read-aloud through `AVSpeechSynthesizer`.
//!
//! The three classes involved are reached through the Objective-C runtime rather
//! than a bindings crate: only a handful of messages are sent.

use std::time::{Duration, Instant};

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, NSObject};
use objc2_foundation::NSString;
use tokio_util::sync::CancellationToken;

use super::{AudioError, STOP_POLL_INTERVAL};

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {}

/// `AVSpeechBoundaryImmediate`.
const SPEECH_BOUNDARY_IMMEDIATE: isize = 0;

/// Longest wait for a voice to load before speech counts as failed.
const SPEECH_START_TIMEOUT: Duration = Duration::from_secs(5);

fn unavailable() -> AudioError {
    AudioError::new("The macOS speech synthesizer is unavailable.")
}

fn new_synthesizer() -> Result<Retained<NSObject>, AudioError> {
    let class = AnyClass::get(c"AVSpeechSynthesizer").ok_or_else(unavailable)?;
    // SAFETY: `+new` on an NSObject subclass takes no arguments and returns an
    // owned instance or nil.
    let synthesizer: Option<Retained<NSObject>> = unsafe { msg_send![class, new] };
    synthesizer.ok_or_else(unavailable)
}

fn new_utterance(text: &str) -> Result<Retained<NSObject>, AudioError> {
    let class = AnyClass::get(c"AVSpeechUtterance").ok_or_else(unavailable)?;
    let text = NSString::from_str(text);
    // SAFETY: `+speechUtteranceWithString:` takes an NSString and returns an
    // autoreleased utterance, which `Retained` retains.
    let utterance: Option<Retained<NSObject>> =
        unsafe { msg_send![class, speechUtteranceWithString: &*text] };
    utterance.ok_or_else(unavailable)
}

fn is_speaking(synthesizer: &NSObject) -> bool {
    // SAFETY: `isSpeaking` is a BOOL property of AVSpeechSynthesizer.
    unsafe { msg_send![synthesizer, isSpeaking] }
}

/// Speaks `text` with the system voice, blocking until it ends or `stop` fires.
pub(super) fn speak(text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
    autoreleasepool(|_| {
        // The synthesizer lives and dies on this thread. Its delegate is unused,
        // so progress is read by polling instead of needing a run loop.
        let synthesizer = new_synthesizer()?;
        let utterance = new_utterance(text)?;
        // SAFETY: the argument is a new utterance that was not enqueued before.
        let () = unsafe { msg_send![&*synthesizer, speakUtterance: &*utterance] };

        let queued_at = Instant::now();
        let mut started = false;
        while !stop.is_cancelled() {
            if is_speaking(&synthesizer) {
                started = true;
            } else if started {
                return Ok(());
            } else if queued_at.elapsed() > SPEECH_START_TIMEOUT {
                return Err(AudioError::new("macOS did not start speaking."));
            }
            std::thread::sleep(STOP_POLL_INTERVAL);
        }
        // SAFETY: takes an AVSpeechBoundary (NSInteger) and returns BOOL.
        let _: bool =
            unsafe { msg_send![&*synthesizer, stopSpeakingAtBoundary: SPEECH_BOUNDARY_IMMEDIATE] };
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks the class and selector bindings without producing any sound.
    #[test]
    fn synthesizer_bindings_resolve_without_speaking() {
        autoreleasepool(|_| {
            let synthesizer = new_synthesizer().expect("synthesizer");
            assert!(!is_speaking(&synthesizer));
            let utterance = new_utterance("Olá, 世界").expect("utterance");
            // SAFETY: `speechString` is an NSString property of the utterance.
            let text: Retained<NSString> = unsafe { msg_send![&*utterance, speechString] };
            assert_eq!(text.to_string(), "Olá, 世界");
        });
    }
}
