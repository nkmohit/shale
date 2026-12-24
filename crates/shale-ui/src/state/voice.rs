//! Dictation and reading aloud.

use shale_core::{DictationStatus, MessageId, NotificationLevel, ReadAloudStatus, VoiceSessionId};

use super::ShaleUiState;
use super::types::CoreEventEffect;

/// Stage of the dictation this window started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationPhase {
    /// Requested, but the microphone is not open yet.
    Starting,
    /// The microphone is on.
    Recording,
    /// The microphone went away, the limit was reached, or the recording could not
    /// be sent. The audio waits for the user to transcribe or discard it.
    Interrupted,
    /// Recording ended and a transcript is on its way.
    Transcribing,
}

/// Dictation started from this window. Sessions of other windows are not tracked,
/// so their transcripts never land in this window's draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationSession {
    pub session_id: VoiceSessionId,
    pub phase: DictationPhase,
    /// The recording was thrown away and only waits for the engine to confirm
    /// that the microphone is closed. A transcript that was already on its way
    /// is dropped.
    pub discarded: bool,
}

/// Message being read aloud. Playback is shared by all windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAloudSession {
    pub session_id: VoiceSessionId,
    pub message_id: MessageId,
}

impl ShaleUiState {
    pub(super) fn apply_dictation_status(
        &mut self,
        session_id: VoiceSessionId,
        status: DictationStatus,
        effect: &mut CoreEventEffect,
    ) {
        let Some(session) = self
            .dictation
            .as_mut()
            .filter(|session| session.session_id == session_id)
        else {
            return;
        };
        match status {
            DictationStatus::Recording => session.phase = DictationPhase::Recording,
            DictationStatus::Transcribing => session.phase = DictationPhase::Transcribing,
            DictationStatus::Interrupted { reason } => {
                session.phase = DictationPhase::Interrupted;
                if !session.discarded {
                    self.push_notification(
                        NotificationLevel::Warning,
                        "Recording kept",
                        format!(
                            "{reason} What you said so far is kept: press the microphone button to transcribe it, or Esc to discard it."
                        ),
                    );
                }
            }
            DictationStatus::Completed { text } => {
                if !session.discarded {
                    effect.insert_dictation = Some(text);
                }
                self.dictation = None;
            }
            DictationStatus::Cancelled => self.dictation = None,
            DictationStatus::Failed { error } => {
                self.dictation = None;
                self.push_notification(NotificationLevel::Error, "Dictation failed", error);
            }
        }
    }

    pub(super) fn apply_read_aloud_status(
        &mut self,
        session_id: VoiceSessionId,
        message_id: MessageId,
        status: ReadAloudStatus,
    ) {
        let is_current = self
            .read_aloud
            .is_some_and(|reading| reading.session_id == session_id);
        match status {
            // Session ids are time-ordered, so a late event of a replaced session
            // cannot take over from the one started after it.
            ReadAloudStatus::Speaking => {
                if self
                    .read_aloud
                    .is_none_or(|reading| reading.session_id <= session_id)
                {
                    self.read_aloud = Some(ReadAloudSession {
                        session_id,
                        message_id,
                    });
                }
            }
            ReadAloudStatus::Finished if is_current => self.read_aloud = None,
            ReadAloudStatus::Failed { error } if is_current => {
                self.read_aloud = None;
                self.push_notification(NotificationLevel::Error, "Could not read aloud", error);
            }
            ReadAloudStatus::Finished | ReadAloudStatus::Failed { .. } => {}
        }
    }
}
