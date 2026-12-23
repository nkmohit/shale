//! Dictation and read-aloud sessions.
//!
//! Each session runs as its own task and is the only emitter of its status
//! events, so a window sees one ordered sequence per session. Device work runs on
//! blocking threads through [`AudioBackend`](crate::voice::AudioBackend).

use std::sync::{Arc, PoisonError};
use std::time::Duration;

use shale_core::{
    AudioCapability, CoreEvent, DictationStatus, MAX_SPEECH_CHUNK_CHARS, MessageId,
    NotificationLevel, ReadAloudStatus, SpeechEngine, VoiceConfig, VoiceSessionId,
    audio_api_base_url, speakable_text, split_speech_chunks,
};
use shale_providers::{OpenAiAudioClient, ProviderError};
use tokio_util::sync::CancellationToken;

use super::EngineState;
use super::providers::resolve_env_api_key;
use crate::voice::AudioClip;

/// Shorter recordings are accidental clicks, and transcription APIs reject them.
const MIN_RECORDING: Duration = Duration::from_millis(100);

/// The dictation and read-aloud sessions in progress, at most one of each.
#[derive(Default)]
pub(super) struct VoiceRuns {
    dictation: Option<DictationRun>,
    read_aloud: Option<ReadAloudRun>,
}

struct DictationRun {
    session_id: VoiceSessionId,
    /// Closes the microphone.
    stop_recording: CancellationToken,
    /// Throws the session away, including a transcription in flight.
    discard: CancellationToken,
}

impl DictationRun {
    fn discard(&self) {
        // Order matters: the session checks `discard` once recording has stopped.
        self.discard.cancel();
        self.stop_recording.cancel();
    }
}

struct ReadAloudRun {
    session_id: VoiceSessionId,
    cancel: CancellationToken,
}

/// Why a session ended without its result.
enum VoiceFailure {
    Cancelled,
    Error(String),
}

impl From<ProviderError> for VoiceFailure {
    fn from(err: ProviderError) -> Self {
        match err {
            ProviderError::Cancelled => Self::Cancelled,
            other => Self::Error(other.to_string()),
        }
    }
}

impl EngineState {
    fn with_voice_runs<T>(&self, update: impl FnOnce(&mut VoiceRuns) -> T) -> T {
        update(
            &mut self
                .voice_runs
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Builds a client for `endpoint_url`, attaching the credential of the
    /// configured provider that has the same base URL. A key is never sent to a
    /// host other than the one it was saved for.
    async fn resolve_audio_client(&self, endpoint_url: &str) -> Result<OpenAiAudioClient, String> {
        let endpoint = audio_api_base_url(endpoint_url).to_owned();
        let store = Arc::clone(&self.store);
        let secrets = Arc::clone(&self.secrets);
        let lookup = endpoint.clone();
        let api_key = tokio::task::spawn_blocking(move || {
            let providers = store
                .list_provider_configs()
                .map_err(|err| format!("Could not load providers: {err}"))?;
            for provider in providers {
                let base_url = if provider.base_url.trim().is_empty() {
                    provider.kind.default_base_url()
                } else {
                    provider.base_url.as_str()
                };
                if !audio_api_base_url(base_url).eq_ignore_ascii_case(&lookup) {
                    continue;
                }
                let saved = secrets
                    .get(&provider.keychain_account)
                    .map_err(|err| format!("Could not read the API key: {err}"))?;
                if let Some(key) = saved.or_else(|| resolve_env_api_key(&provider)) {
                    return Ok(Some(key));
                }
            }
            Ok::<_, String>(None)
        })
        .await
        .map_err(|err| format!("Could not load providers: {err}"))??;
        OpenAiAudioClient::new_with_pool(&endpoint, api_key, &self.http_client_pool)
            .map_err(|err| err.to_string())
    }
}

pub(super) fn dispatch_start_dictation(state: &Arc<EngineState>, session_id: VoiceSessionId) {
    let stop_recording = state.shutdown.child_token();
    let discard = state.shutdown.child_token();
    state.with_voice_runs(|runs| {
        // Speech output would otherwise be picked up by the microphone.
        if let Some(reading) = runs.read_aloud.take() {
            reading.cancel.cancel();
        }
        let previous = runs.dictation.replace(DictationRun {
            session_id,
            stop_recording: stop_recording.clone(),
            discard: discard.clone(),
        });
        if let Some(previous) = previous {
            previous.discard();
        }
    });

    let state = Arc::clone(state);
    tokio::spawn(async move {
        let outcome = run_dictation(&state, session_id, stop_recording, &discard).await;
        state.with_voice_runs(|runs| {
            if runs
                .dictation
                .as_ref()
                .is_some_and(|run| run.session_id == session_id)
            {
                runs.dictation = None;
            }
        });
        let status = match outcome {
            // A discard that raced with the response still wins.
            _ if discard.is_cancelled() => DictationStatus::Cancelled,
            Ok(text) => DictationStatus::Completed { text },
            Err(VoiceFailure::Cancelled) => DictationStatus::Cancelled,
            Err(VoiceFailure::Error(error)) => DictationStatus::Failed { error },
        };
        state.emit(CoreEvent::DictationUpdated { session_id, status });
    });
}

pub(super) fn dispatch_stop_dictation(state: &Arc<EngineState>, session_id: VoiceSessionId) {
    state.with_voice_runs(|runs| {
        if let Some(run) = &runs.dictation
            && run.session_id == session_id
        {
            run.stop_recording.cancel();
        }
    });
}

pub(super) fn dispatch_cancel_dictation(state: &Arc<EngineState>, session_id: VoiceSessionId) {
    state.with_voice_runs(|runs| {
        if let Some(run) = &runs.dictation
            && run.session_id == session_id
        {
            run.discard();
        }
    });
}

async fn run_dictation(
    state: &Arc<EngineState>,
    session_id: VoiceSessionId,
    stop_recording: CancellationToken,
    discard: &CancellationToken,
) -> Result<String, VoiceFailure> {
    let voice = state.current_preferences().voice;
    if !voice.can_transcribe() {
        return Err(VoiceFailure::Error(
            "Choose a transcription endpoint in Settings → General → Voice first.".into(),
        ));
    }
    // A bad endpoint is reported before the microphone opens, not after the user
    // has finished talking.
    let client = state
        .resolve_audio_client(&voice.transcription_endpoint_url)
        .await
        .map_err(VoiceFailure::Error)?;
    if stop_recording.is_cancelled() {
        return Err(VoiceFailure::Cancelled);
    }

    let recorder = Arc::clone(state);
    let clip = tokio::task::spawn_blocking(move || {
        recorder.audio.record(&stop_recording, &mut || {
            recorder.emit(CoreEvent::DictationUpdated {
                session_id,
                status: DictationStatus::Recording,
            });
        })
    })
    .await
    .map_err(|err| VoiceFailure::Error(format!("Recording stopped unexpectedly: {err}")))?
    .map_err(|err| VoiceFailure::Error(err.to_string()))?;
    if discard.is_cancelled() {
        return Err(VoiceFailure::Cancelled);
    }
    check_recording(&clip).map_err(|message| VoiceFailure::Error(message.into()))?;

    state.emit(CoreEvent::DictationUpdated {
        session_id,
        status: DictationStatus::Transcribing,
    });
    let text = client
        .transcribe(
            &clip.to_wav(),
            &voice.transcription_model,
            Some(&voice.transcription_language),
            discard,
        )
        .await?;
    if text.is_empty() {
        return Err(VoiceFailure::Error("No speech was recognized.".into()));
    }
    Ok(text)
}

/// Rejects recordings that cannot contain speech before they are uploaded.
fn check_recording(clip: &AudioClip) -> Result<(), &'static str> {
    if clip.duration() < MIN_RECORDING {
        Err("The recording was too short. Speak, then stop dictation.")
    } else if clip.is_digital_silence() {
        // macOS delivers zeroes instead of an error when access is denied.
        Err(
            "The microphone sent only silence. Check that it is not muted and that Shale may use it in your system's privacy settings.",
        )
    } else {
        Ok(())
    }
}

pub(super) fn dispatch_read_aloud(
    state: &Arc<EngineState>,
    session_id: VoiceSessionId,
    message_id: MessageId,
    content: String,
) {
    let cancel = state.shutdown.child_token();
    state.with_voice_runs(|runs| {
        let previous = runs.read_aloud.replace(ReadAloudRun {
            session_id,
            cancel: cancel.clone(),
        });
        if let Some(previous) = previous {
            previous.cancel.cancel();
        }
    });

    let state = Arc::clone(state);
    tokio::spawn(async move {
        let emit = |status| {
            state.emit(CoreEvent::ReadAloudUpdated {
                session_id,
                message_id,
                status,
            });
        };
        emit(ReadAloudStatus::Speaking);
        let outcome = run_read_aloud(&state, &content, &cancel).await;
        state.with_voice_runs(|runs| {
            if runs
                .read_aloud
                .as_ref()
                .is_some_and(|run| run.session_id == session_id)
            {
                runs.read_aloud = None;
            }
        });
        emit(match outcome {
            Err(VoiceFailure::Error(error)) if !cancel.is_cancelled() => {
                ReadAloudStatus::Failed { error }
            }
            _ => ReadAloudStatus::Finished,
        });
    });
}

pub(super) fn dispatch_stop_read_aloud(state: &Arc<EngineState>, session_id: VoiceSessionId) {
    state.with_voice_runs(|runs| {
        if let Some(run) = &runs.read_aloud
            && run.session_id == session_id
        {
            run.cancel.cancel();
        }
    });
}

async fn run_read_aloud(
    state: &Arc<EngineState>,
    content: &str,
    cancel: &CancellationToken,
) -> Result<(), VoiceFailure> {
    let voice = state.current_preferences().voice;
    let passages = split_speech_chunks(&speakable_text(content), MAX_SPEECH_CHUNK_CHARS);
    if passages.is_empty() {
        return Err(VoiceFailure::Error(
            "This message has no text to read.".into(),
        ));
    }
    match voice.speech_engine {
        SpeechEngine::System => {
            for passage in passages {
                if cancel.is_cancelled() {
                    return Err(VoiceFailure::Cancelled);
                }
                let audio = Arc::clone(&state.audio);
                let stop = cancel.clone();
                run_device(move || audio.speak(&passage, &stop)).await?;
            }
            Ok(())
        }
        SpeechEngine::Endpoint => speak_through_endpoint(state, &voice, &passages, cancel).await,
    }
}

/// Plays each passage while the next one is being synthesized, so long messages
/// have no pause between passages.
async fn speak_through_endpoint(
    state: &Arc<EngineState>,
    voice: &VoiceConfig,
    passages: &[String],
    cancel: &CancellationToken,
) -> Result<(), VoiceFailure> {
    if voice.speech_endpoint_url.is_empty() {
        return Err(VoiceFailure::Error(
            "Choose a speech endpoint in Settings → General → Voice, or switch to system voices."
                .into(),
        ));
    }
    let client = state
        .resolve_audio_client(&voice.speech_endpoint_url)
        .await
        .map_err(VoiceFailure::Error)?;
    let synthesize = async |passage: &String| -> Result<AudioClip, VoiceFailure> {
        let wav = client
            .synthesize(passage, &voice.speech_model, &voice.speech_voice, cancel)
            .await?;
        AudioClip::from_wav(&wav).map_err(|err| VoiceFailure::Error(err.to_string()))
    };

    let mut upcoming = passages.iter();
    let mut clip = match upcoming.next() {
        Some(passage) => synthesize(passage).await?,
        None => return Ok(()),
    };
    loop {
        let audio = Arc::clone(&state.audio);
        let stop = cancel.clone();
        let next_passage = upcoming.next();
        let (played, next_clip) =
            tokio::join!(run_device(move || audio.play(&clip, &stop)), async {
                match next_passage {
                    Some(passage) => Some(synthesize(passage).await),
                    None => None,
                }
            });
        played?;
        if cancel.is_cancelled() {
            return Err(VoiceFailure::Cancelled);
        }
        match next_clip {
            Some(next) => clip = next?,
            None => return Ok(()),
        }
    }
}

/// Runs one blocking device call off the async workers.
async fn run_device(
    call: impl FnOnce() -> Result<(), crate::voice::AudioError> + Send + 'static,
) -> Result<(), VoiceFailure> {
    tokio::task::spawn_blocking(call)
        .await
        .map_err(|err| VoiceFailure::Error(format!("Audio stopped unexpectedly: {err}")))?
        .map_err(|err| VoiceFailure::Error(err.to_string()))
}

pub(super) fn dispatch_list_audio_models(
    state: &Arc<EngineState>,
    endpoint_url: String,
    capability: AudioCapability,
) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let listed = match state.resolve_audio_client(&endpoint_url).await {
            Ok(client) => client
                .list_models(capability, &state.shutdown)
                .await
                .map_err(|err| err.to_string()),
            Err(err) => Err(err),
        };
        match listed {
            Ok(models) => {
                if models.is_empty() {
                    state.notify(
                        NotificationLevel::Info,
                        "No audio models listed",
                        "The endpoint lists no matching model. You can still type a model name.",
                    );
                }
                state.emit(CoreEvent::AudioModelsListed {
                    endpoint_url,
                    capability,
                    models,
                });
            }
            Err(err) => state.notify(
                NotificationLevel::Warning,
                "Could not list audio models",
                err,
            ),
        }
    });
}
