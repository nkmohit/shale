//! Microphone capture, audio playback and operating-system text-to-speech.
//!
//! [`AudioBackend`] is the seam between the engine and real devices. The engine
//! only ever calls it from blocking worker threads, and tests replace it with a
//! fake so no test opens a microphone or makes a sound.
//!
//! macOS and Windows use `cpal` for streams plus the native speech synthesizer
//! (`AVSpeechSynthesizer`, SAPI). Linux drives the standard PulseAudio, ALSA and
//! speech-dispatcher command-line clients instead, so the binary does not gain a
//! hard link to `libasound` that would stop it from starting where it is absent.

mod clip;
#[cfg(any(all(feature = "native-audio", target_os = "linux"), all(test, unix)))]
mod linux;
#[cfg(all(feature = "native-audio", target_os = "macos"))]
mod macos_session;
#[cfg(all(feature = "native-audio", target_os = "macos"))]
mod macos_speech;
#[cfg(all(
    feature = "native-audio",
    any(target_os = "macos", target_os = "windows")
))]
mod streams;
#[cfg(all(feature = "native-audio", target_os = "windows"))]
mod windows_session;
#[cfg(all(feature = "native-audio", target_os = "windows"))]
mod windows_speech;

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio_util::sync::CancellationToken;

pub use clip::{AudioClip, DICTATION_SAMPLE_RATE, WavError};

/// Longest single dictation. At 16 kHz mono 16-bit this is about 19 MB, which
/// stays under the 25 MB upload limit of the OpenAI transcription API.
pub const MAX_RECORDING: Duration = Duration::from_secs(10 * 60);

/// How often blocking device loops check whether they were asked to stop.
#[cfg_attr(not(feature = "native-audio"), allow(dead_code))]
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(30);

/// Failure reported by an [`AudioBackend`], worded for display to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioError(String);

impl AudioError {
    /// Wraps a user-facing message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioError {}

/// Audio captured by [`AudioBackend::record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    /// What was captured, also when the device failed part-way.
    pub clip: AudioClip,
    /// Why the device stopped before it was asked to, if it did.
    pub failure: Option<AudioError>,
}

impl Recording {
    /// A recording that ended because it was stopped or reached the limit.
    #[must_use]
    pub fn complete(clip: AudioClip) -> Self {
        Self {
            clip,
            failure: None,
        }
    }

    /// A recording cut short by `failure`. Keeps the audio captured before it.
    ///
    /// # Errors
    /// Returns `failure` when nothing was captured, so there is nothing to keep.
    pub fn cut_short(clip: AudioClip, failure: AudioError) -> Result<Self, AudioError> {
        if clip.samples.is_empty() {
            return Err(failure);
        }
        Ok(Self {
            clip,
            failure: Some(failure),
        })
    }
}

/// Audio devices and OS speech used by the engine.
///
/// Every method blocks until the work is done or `stop` is cancelled, so callers
/// must run them on a blocking thread.
pub trait AudioBackend: fmt::Debug + Send + Sync {
    /// Records from the default microphone until `stop` fires or
    /// [`MAX_RECORDING`] elapses, then returns what was captured. Calls
    /// `on_started` once the device is open. A device that fails part-way still
    /// returns the audio captured before that, with [`Recording::failure`] set.
    ///
    /// # Errors
    /// Returns [`AudioError`] when the microphone fails before capturing anything.
    fn record(
        &self,
        stop: &CancellationToken,
        on_started: &mut dyn FnMut(),
    ) -> Result<Recording, AudioError>;

    /// Plays `clip` on the default output. Returns early without error when
    /// `stop` fires.
    ///
    /// # Errors
    /// Returns [`AudioError`] when no output device can be opened or it fails.
    fn play(&self, clip: &AudioClip, stop: &CancellationToken) -> Result<(), AudioError>;

    /// Speaks `text` with the operating system's default voice. Returns early
    /// without error when `stop` fires.
    ///
    /// # Errors
    /// Returns [`AudioError`] when the platform has no working speech engine.
    fn speak(&self, text: &str, stop: &CancellationToken) -> Result<(), AudioError>;

    /// Whether the user's session is locked or another user is at the screen.
    /// `false` when the system does not say.
    fn is_screen_locked(&self) -> bool {
        false
    }

    /// The time of day, which goes on while the computer sleeps.
    fn wall_clock(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Returns the audio backend for this platform. Creating it touches no device.
#[must_use]
pub fn native_audio_backend() -> Arc<dyn AudioBackend> {
    #[cfg(all(
        feature = "native-audio",
        any(target_os = "macos", target_os = "windows")
    ))]
    {
        Arc::new(NativeAudioBackend)
    }
    #[cfg(all(feature = "native-audio", target_os = "linux"))]
    {
        Arc::new(linux::CommandAudioBackend::default())
    }
    #[cfg(not(all(
        feature = "native-audio",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    )))]
    {
        Arc::new(UnsupportedAudioBackend)
    }
}

/// `cpal` streams plus the platform speech synthesizer.
#[cfg(all(
    feature = "native-audio",
    any(target_os = "macos", target_os = "windows")
))]
#[derive(Debug)]
struct NativeAudioBackend;

#[cfg(all(
    feature = "native-audio",
    any(target_os = "macos", target_os = "windows")
))]
impl AudioBackend for NativeAudioBackend {
    fn record(
        &self,
        stop: &CancellationToken,
        on_started: &mut dyn FnMut(),
    ) -> Result<Recording, AudioError> {
        streams::record(stop, on_started)
    }

    fn play(&self, clip: &AudioClip, stop: &CancellationToken) -> Result<(), AudioError> {
        streams::play(clip, stop)
    }

    fn speak(&self, text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
        #[cfg(target_os = "macos")]
        return macos_speech::speak(text, stop);
        #[cfg(target_os = "windows")]
        return windows_speech::speak(text, stop);
    }

    fn is_screen_locked(&self) -> bool {
        #[cfg(target_os = "macos")]
        return macos_session::is_locked();
        #[cfg(target_os = "windows")]
        return windows_session::is_locked();
    }
}

/// Backend for builds without `native-audio` and for other platforms.
#[cfg(not(all(
    feature = "native-audio",
    any(target_os = "macos", target_os = "windows", target_os = "linux")
)))]
#[derive(Debug)]
struct UnsupportedAudioBackend;

#[cfg(not(all(
    feature = "native-audio",
    any(target_os = "macos", target_os = "windows", target_os = "linux")
)))]
impl AudioBackend for UnsupportedAudioBackend {
    fn record(
        &self,
        _stop: &CancellationToken,
        _on_started: &mut dyn FnMut(),
    ) -> Result<Recording, AudioError> {
        Err(AudioError::new("This build of Shale has no audio support."))
    }

    fn play(&self, _clip: &AudioClip, _stop: &CancellationToken) -> Result<(), AudioError> {
        Err(AudioError::new("This build of Shale has no audio support."))
    }

    fn speak(&self, _text: &str, _stop: &CancellationToken) -> Result<(), AudioError> {
        Err(AudioError::new("This build of Shale has no audio support."))
    }
}
