//! Dictation and read-aloud sessions.
//!
//! Each session runs as its own task and is the only emitter of its status
//! events, so a window sees one ordered sequence per session. Device work runs on
//! blocking threads through [`AudioBackend`](crate::voice::AudioBackend).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use shale_core::{
    AudioCapability, CoreEvent, DictationStatus, MAX_SPEECH_CHUNK_CHARS, MessageId,
    NotificationLevel, ReadAloudStatus, SpeechEngine, VoiceConfig, VoiceSessionId,
    audio_api_base_url, speakable_text, split_speech_chunks,
};
use shale_providers::{OpenAiAudioClient, ProviderError, is_local_network_url};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::EngineState;
use super::preferences::read_preferences;
use super::providers::resolve_env_api_key;
use super::scheduler::LaneKey;
use crate::voice::{AudioBackend, AudioClip, MAX_RECORDING};

/// Shorter recordings are accidental clicks, and transcription APIs reject them.
const MIN_RECORDING: Duration = Duration::from_millis(100);

/// How often the clock is compared while the microphone is open.
const CLOCK_CHECK_INTERVAL: Duration = Duration::from_millis(100);

/// How often the system is asked whether the screen is locked. On Linux each
/// question starts a small program.
const LOCK_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// A jump of the clock between two checks that means the computer was asleep. A
/// busy computer delays a check too, but not for this long.
const SLEEP_GAP: Duration = Duration::from_secs(5);

/// The dictation and read-aloud sessions in progress, at most one of each.
#[derive(Default)]
pub(super) struct VoiceRuns {
    dictation: Option<DictationRun>,
    read_aloud: Option<ReadAloudRun>,
    /// Held by a read-aloud session until it has let go of the device. Stopping
    /// speech on Linux cancels the messages of every client, so a session that
    /// starts before the previous one is done would be silenced by it.
    speech_output: Arc<tokio::sync::Mutex<()>>,
    /// The voice settings the user chose last, stored or not. This is the only
    /// record of that choice: every save writes it, every window is shown it, and
    /// nothing is sent unless the stored settings are the same.
    chosen_settings: VoiceConfig,
}

struct DictationRun {
    session_id: VoiceSessionId,
    /// Closes the microphone.
    stop_recording: CancellationToken,
    /// Gets a message only when the user finishes the dictation. Without one
    /// nothing is uploaded, whatever else ended the recording.
    finish_requests: mpsc::Sender<()>,
    /// Whether the active preset is local only. Set by each request to finish,
    /// and turned on when such a preset is chosen after it.
    local_network_only: watch::Sender<bool>,
    /// Throws the session away, including a transcription in flight.
    discard: CancellationToken,
}

impl DictationRun {
    fn finish(&self, local_network_only: bool) {
        // Order matters: the session looks for a request once recording has stopped,
        // and reads the restriction once it has a request.
        self.local_network_only.send_replace(local_network_only);
        // If it is full, a request waits already.
        let _ = self.finish_requests.try_send(());
        self.stop_recording.cancel();
    }

    fn discard(&self) {
        // Order matters: the session checks `discard` once recording has stopped.
        self.discard.cancel();
        self.stop_recording.cancel();
    }
}

struct ReadAloudRun {
    session_id: VoiceSessionId,
    cancel: CancellationToken,
    /// Whether the active preset is local only. Never cleared during a session.
    local_network_only: watch::Sender<bool>,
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
    ///
    /// With `local_network_only`, endpoints elsewhere are refused.
    async fn resolve_audio_client(
        &self,
        endpoint_url: &str,
        local_network_only: bool,
    ) -> Result<OpenAiAudioClient, String> {
        let endpoint = audio_api_base_url(endpoint_url).to_owned();
        if local_network_only && !is_local_network_url(&endpoint) {
            return Err(
                "The active preset is local only, but the voice endpoint is not on this computer or your local network, so Shale does not use it. Set a local endpoint in Settings → General → Voice, or choose another preset."
                    .into(),
            );
        }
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
        let pool = Arc::clone(&self.http_client_pool);
        // A new client can read the OS proxy settings and the certificate store,
        // which must not hold up an async worker.
        tokio::task::spawn_blocking(move || {
            if local_network_only {
                OpenAiAudioClient::new_local_only_with_pool(&endpoint, api_key, &pool)
            } else {
                OpenAiAudioClient::new_with_pool(&endpoint, api_key, &pool)
            }
        })
        .await
        .map_err(|err| format!("The voice client could not be created: {err}"))?
        .map_err(|err| err.to_string())
    }

    /// Waits until the work queued in `lane` so far is done, so a change made just
    /// before a command is not missed.
    async fn settle_lane(&self, lane: LaneKey) {
        let (reply, settled) = oneshot::channel::<()>();
        self.enqueue_lane(lane, async move {
            let _ = reply.send(());
        });
        // The lane drops its work only at shutdown, which ends every session.
        let _ = settled.await;
    }

    /// Returns the voice settings after every save requested so far, or says why
    /// they cannot be used. They can only when what the user chose is also what is
    /// stored. Both are read again each time, so there is no state in between that
    /// another save could clear.
    async fn latest_voice_settings(&self) -> Result<VoiceConfig, String> {
        self.settle_lane(LaneKey::Preferences).await;
        let store = Arc::clone(&self.store);
        let stored = tokio::task::spawn_blocking(move || read_preferences(&store))
            .await
            .map_err(|err| format!("Could not load the voice settings: {err}"))?
            .map_err(|err| format!("Could not load the voice settings: {err}"))?
            .map(|decoded| decoded.preferences)
            .unwrap_or_default();
        let mut stored = stored.voice;
        stored.sanitize();
        if stored != self.chosen_voice_settings() {
            return Err(
                "Your last change of the voice settings is not saved. Until it is, Shale uses neither the old nor the new ones. Save them again in Settings → General → Voice."
                    .into(),
            );
        }
        Ok(stored)
    }

    pub(super) fn chosen_voice_settings(&self) -> VoiceConfig {
        self.with_voice_runs(|runs| runs.chosen_settings.clone())
    }

    /// Records the user's choice. Only for settings that come from the user or, at
    /// startup, from the store.
    pub(super) fn choose_voice_settings(&self, voice: VoiceConfig) {
        self.with_voice_runs(|runs| runs.chosen_settings = voice);
    }

    /// Keeps the running dictation and the message being read aloud away from
    /// hosted endpoints, for when a local-only preset becomes active part-way.
    pub(super) fn keep_voice_on_local_network(&self) {
        self.with_voice_runs(|runs| {
            if let Some(dictation) = &runs.dictation {
                dictation.local_network_only.send_replace(true);
            }
            if let Some(reading) = &runs.read_aloud {
                reading.local_network_only.send_replace(true);
            }
        });
    }
}

pub(super) fn dispatch_start_dictation(
    state: &Arc<EngineState>,
    session_id: VoiceSessionId,
    local_network_only: bool,
) {
    let stop_recording = state.shutdown.child_token();
    let (finish_sender, mut finish_requests) = mpsc::channel(1);
    let (restriction_sender, restriction) = watch::channel(local_network_only);
    let discard = state.shutdown.child_token();
    let started = state.with_voice_runs(|runs| {
        // Replacing a dictation would lose a recording the user still counts on.
        if runs
            .dictation
            .as_ref()
            .is_some_and(|run| !run.discard.is_cancelled())
        {
            return false;
        }
        // Speech output would otherwise be picked up by the microphone.
        if let Some(reading) = runs.read_aloud.take() {
            reading.cancel.cancel();
        }
        runs.dictation = Some(DictationRun {
            session_id,
            stop_recording: stop_recording.clone(),
            finish_requests: finish_sender,
            local_network_only: restriction_sender,
            discard: discard.clone(),
        });
        true
    });
    if !started {
        state.emit(CoreEvent::DictationUpdated {
            session_id,
            status: DictationStatus::Failed {
                error: "Another dictation is not finished yet. Transcribe or discard it first."
                    .into(),
            },
        });
        return;
    }

    let state = Arc::clone(state);
    tokio::spawn(async move {
        let outcome = run_dictation(
            &state,
            session_id,
            &restriction,
            stop_recording,
            &mut finish_requests,
            &discard,
        )
        .await;
        let status = match outcome {
            // A discard that raced with the response still wins.
            _ if discard.is_cancelled() => DictationStatus::Cancelled,
            Ok(text) => DictationStatus::Completed { text },
            Err(VoiceFailure::Cancelled) => DictationStatus::Cancelled,
            Err(VoiceFailure::Error(error)) => DictationStatus::Failed { error },
        };
        state.with_voice_runs(|runs| {
            if runs
                .dictation
                .as_ref()
                .is_some_and(|run| run.session_id == session_id)
            {
                runs.dictation = None;
            }
            // Under the lock, so that a cancel arriving now is not answered first.
            state.emit(CoreEvent::DictationUpdated { session_id, status });
        });
    });
}

pub(super) fn dispatch_stop_dictation(
    state: &Arc<EngineState>,
    session_id: VoiceSessionId,
    local_network_only: bool,
) {
    with_dictation(state, session_id, |run| run.finish(local_network_only));
}

pub(super) fn dispatch_cancel_dictation(state: &Arc<EngineState>, session_id: VoiceSessionId) {
    with_dictation(state, session_id, DictationRun::discard);
}

/// Applies `action` to the dictation `session_id`. A session that is already over
/// is reported as cancelled: its window missed the end, and without an answer its
/// button would stay stuck.
fn with_dictation(
    state: &EngineState,
    session_id: VoiceSessionId,
    action: impl FnOnce(&DictationRun),
) {
    state.with_voice_runs(|runs| match &runs.dictation {
        Some(run) if run.session_id == session_id => action(run),
        _ => state.emit(CoreEvent::DictationUpdated {
            session_id,
            status: DictationStatus::Cancelled,
        }),
    });
}

async fn run_dictation(
    state: &Arc<EngineState>,
    session_id: VoiceSessionId,
    restriction: &watch::Receiver<bool>,
    stop_recording: CancellationToken,
    finish_requests: &mut mpsc::Receiver<()>,
    discard: &CancellationToken,
) -> Result<String, VoiceFailure> {
    // A bad endpoint is reported before the microphone opens, not after the user
    // has finished talking.
    let voice = state
        .latest_voice_settings()
        .await
        .map_err(VoiceFailure::Error)?;
    let local_network_only = *restriction.borrow();
    transcription_client(state, &voice, local_network_only)
        .await
        .map_err(VoiceFailure::Error)?;
    if stop_recording.is_cancelled() {
        return Err(VoiceFailure::Cancelled);
    }

    let recorder = Arc::clone(state);
    let stop = stop_recording.child_token();
    // Also ends the watch when this function returns early.
    let _watch = stop.clone().drop_guard();
    let user_left = end_recording_when_user_leaves(Arc::clone(&state.audio), stop.clone());
    let recording = tokio::task::spawn_blocking(move || {
        recorder.audio.record(&stop, &mut || {
            recorder.emit(CoreEvent::DictationUpdated {
                session_id,
                status: DictationStatus::Recording,
            });
        })
    })
    .await
    .map_err(|err| VoiceFailure::Error(format!("Recording stopped unexpectedly: {err}")))?
    .map_err(|err| VoiceFailure::Error(err.to_string()))?;
    // The device is closed now, whoever closed it.
    let stopped = stop_recording.is_cancelled();
    stop_recording.cancel();
    if discard.is_cancelled() {
        return Err(VoiceFailure::Cancelled);
    }
    let clip = recording.clip;
    check_recording(&clip).map_err(|message| {
        VoiceFailure::Error(
            recording
                .failure
                .as_ref()
                .map_or_else(|| message.to_owned(), ToString::to_string),
        )
    })?;
    let mut request = finish_requests.try_recv().ok();
    // Why the audio has to wait for the user instead of being uploaded.
    let mut hold = None;
    if request.is_none() {
        if stopped {
            // Only shutdown closes the microphone without finishing or discarding.
            return Err(VoiceFailure::Cancelled);
        }
        // The microphone went away, the user left or the limit was reached. Keep
        // the audio, but leave it to the user whether it is uploaded.
        hold = Some(match (user_left.get(), recording.failure) {
            (Some(reason), _) => (*reason).to_owned(),
            (None, Some(failure)) => failure.to_string(),
            (None, None) => format!(
                "The recording reached the limit of {} minutes.",
                MAX_RECORDING.as_secs() / 60
            ),
        });
    }

    let wav = clip.to_wav();
    // The audio can wait for the user for a long time, so keep only one copy.
    drop(clip);
    // The endpoint the user knows the audio goes to. `None` after they were asked
    // to choose one.
    let mut expected_endpoint = Some(endpoint_of(&voice));
    // Every endpoint an upload was started to. How much of it arrived is unknown,
    // so from then on no message may sound as if the audio never left.
    let mut contacted: Vec<String> = Vec::new();
    loop {
        if let Some(mut reason) = hold.take() {
            if !contacted.is_empty() {
                reason.push_str(&format!(
                    " Some or all of the recording may already have reached {}.",
                    contacted.join(" and ")
                ));
            }
            // A second click on the button must not answer a question that the
            // user has not seen yet.
            while finish_requests.try_recv().is_ok() {}
            state.emit(CoreEvent::DictationUpdated {
                session_id,
                status: DictationStatus::Interrupted { reason },
            });
            request = tokio::select! {
                biased;
                () = discard.cancelled() => None,
                answer = finish_requests.recv() => answer,
            };
        }
        if request.is_none() {
            return Err(VoiceFailure::Cancelled);
        }

        // Settings can change while recording and while the audio waits, so they
        // are read again right before every upload.
        let voice = match state.latest_voice_settings().await {
            Ok(voice) => voice,
            Err(reason) => {
                hold = Some(reason);
                continue;
            }
        };
        let local_network_only = *restriction.borrow();
        let client = match transcription_client(state, &voice, local_network_only).await {
            Ok(client) => client,
            Err(reason) => {
                expected_endpoint = None;
                hold = Some(reason);
                continue;
            }
        };
        let endpoint = endpoint_of(&voice);
        if expected_endpoint
            .as_ref()
            .is_some_and(|expected| *expected != endpoint)
        {
            hold = Some(format!(
                "The transcription endpoint is now {endpoint}. Shale asks before it sends the recording there."
            ));
            expected_endpoint = Some(endpoint);
            continue;
        }
        expected_endpoint = Some(endpoint.clone());
        // Reading the key can take a while, for example when the system asks for
        // permission. The settings and the preset may be different by now.
        state.settle_lane(LaneKey::Presets).await;
        if state.latest_voice_settings().await.as_ref() != Ok(&voice)
            || *restriction.borrow() != local_network_only
        {
            continue;
        }
        if discard.is_cancelled() {
            return Err(VoiceFailure::Cancelled);
        }

        state.emit(CoreEvent::DictationUpdated {
            session_id,
            status: DictationStatus::Transcribing,
        });
        if !contacted.contains(&endpoint) {
            contacted.push(endpoint);
        }
        let upload = client.transcribe(
            &wav,
            &voice.transcription_model,
            Some(&voice.transcription_language),
            discard,
        );
        let stays_local = client.stays_on_local_network();
        let Some(transcribed) = unless_local_only(restriction, stays_local, upload).await else {
            hold = Some(
                "Shale stopped waiting for the text, because you chose a local only preset.".into(),
            );
            continue;
        };
        match transcribed {
            Ok(text) if text.is_empty() => {
                return Err(VoiceFailure::Error("No speech was recognized.".into()));
            }
            Ok(text) => return Ok(text),
            Err(ProviderError::Cancelled) => return Err(VoiceFailure::Cancelled),
            // A network failure must not cost the user what they said.
            Err(err) => hold = Some(format!("The transcription failed ({err}).")),
        }
    }
}

/// Runs `request`. When a local only preset is chosen meanwhile, drops it, which
/// stops the transfer, and returns `None`. A request that `stays_local` is allowed
/// under such a preset and goes on.
async fn unless_local_only<T>(
    restriction: &watch::Receiver<bool>,
    stays_local: bool,
    request: impl Future<Output = T>,
) -> Option<T> {
    let mut restriction = restriction.clone();
    let became_local_only = async { restriction.wait_for(|only| *only).await.is_ok() };
    tokio::select! {
        biased;
        true = became_local_only, if !stays_local => None,
        result = request => Some(result),
    }
}

/// Ends the recording by firing `stop` when the computer was asleep or its screen
/// gets locked, and then holds the reason. Nobody expects a microphone to be on
/// after that. The watch ends with `stop`.
///
/// Sleep is read from the clock, which works the same everywhere and needs no
/// event from the UI thread: GPUI reports only waking up, not falling asleep.
fn end_recording_when_user_leaves(
    audio: Arc<dyn AudioBackend>,
    stop: CancellationToken,
) -> Arc<OnceLock<&'static str>> {
    let reason = Arc::new(OnceLock::new());
    let user_left = Arc::clone(&reason);
    tokio::task::spawn_blocking(move || {
        // Only a change counts, so that a system that always claims to be locked
        // does not make dictation impossible.
        let locked_at_start = audio.is_screen_locked();
        let mut last_lock_check = Instant::now();
        let mut last_time = audio.wall_clock();
        while !stop.is_cancelled() {
            std::thread::sleep(CLOCK_CHECK_INTERVAL);
            let time = audio.wall_clock();
            // An error means that the clock was set back, which says nothing.
            let gap = time.duration_since(last_time).unwrap_or_default();
            last_time = time;
            if gap >= SLEEP_GAP {
                let _ = user_left.set("The recording ended, because the computer was asleep.");
                stop.cancel();
            } else if !locked_at_start && last_lock_check.elapsed() >= LOCK_CHECK_INTERVAL {
                if audio.is_screen_locked() {
                    let _ = user_left.set("The recording ended, because the screen was locked.");
                    stop.cancel();
                }
                last_lock_check = Instant::now();
            }
        }
    });
    reason
}

/// The address recordings are sent to, without the parts that do not matter.
fn endpoint_of(voice: &VoiceConfig) -> String {
    audio_api_base_url(&voice.transcription_endpoint_url).to_owned()
}

/// Builds the client for the configured transcription endpoint, or says what the
/// user has to set up.
async fn transcription_client(
    state: &EngineState,
    voice: &VoiceConfig,
    local_network_only: bool,
) -> Result<OpenAiAudioClient, String> {
    if !voice.can_transcribe() {
        return Err(
            "There is no transcription endpoint. Choose one in Settings → General → Voice first."
                .into(),
        );
    }
    state
        .resolve_audio_client(&voice.transcription_endpoint_url, local_network_only)
        .await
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
    local_network_only: bool,
) {
    let cancel = state.shutdown.child_token();
    let (restriction_sender, restriction) = watch::channel(local_network_only);
    let microphone_open = state.with_voice_runs(|runs| {
        // The microphone would pick the speech up and put it in the transcript.
        if runs
            .dictation
            .as_ref()
            .is_some_and(|run| !run.stop_recording.is_cancelled())
        {
            return true;
        }
        let previous = runs.read_aloud.replace(ReadAloudRun {
            session_id,
            cancel: cancel.clone(),
            local_network_only: restriction_sender,
        });
        if let Some(previous) = previous {
            previous.cancel.cancel();
        }
        false
    });
    if microphone_open {
        state.emit(CoreEvent::ReadAloudUpdated {
            session_id,
            message_id,
            status: ReadAloudStatus::Failed {
                error: "The microphone is on. Finish or discard the dictation first.".into(),
            },
        });
        return;
    }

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
        let outcome = run_read_aloud(&state, &content, &restriction, &cancel).await;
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
    restriction: &watch::Receiver<bool>,
    cancel: &CancellationToken,
) -> Result<(), VoiceFailure> {
    let speech_output = state.with_voice_runs(|runs| Arc::clone(&runs.speech_output));
    let _speech_output = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(VoiceFailure::Cancelled),
        output = speech_output.lock() => output,
    };
    let voice = state
        .latest_voice_settings()
        .await
        .map_err(VoiceFailure::Error)?;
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
        SpeechEngine::Endpoint => {
            speak_through_endpoint(state, &voice, &passages, restriction, cancel).await
        }
    }
}

/// Plays each passage while the next one is being synthesized, so long messages
/// have no pause between passages.
async fn speak_through_endpoint(
    state: &Arc<EngineState>,
    voice: &VoiceConfig,
    passages: &[String],
    restriction: &watch::Receiver<bool>,
    cancel: &CancellationToken,
) -> Result<(), VoiceFailure> {
    if voice.speech_endpoint_url.is_empty() {
        return Err(VoiceFailure::Error(
            "Choose a speech endpoint in Settings → General → Voice, or switch to system voices."
                .into(),
        ));
    }
    // Set once text was sent. A refusal after that must not sound as if none was.
    let contacted = AtomicBool::new(false);
    let refuse = |mut reason: String| {
        if contacted.load(Ordering::SeqCst) {
            reason.push_str(&format!(
                " Text of this message may already have reached {}.",
                audio_api_base_url(&voice.speech_endpoint_url)
            ));
        }
        VoiceFailure::Error(reason)
    };
    let synthesize = async |passage: &String| -> Result<AudioClip, VoiceFailure> {
        // The settings and the preset can change while a long message is read, so
        // both are checked before every passage.
        let client = loop {
            let restricted = *restriction.borrow();
            let client = state
                .resolve_audio_client(&voice.speech_endpoint_url, restricted)
                .await
                .map_err(&refuse)?;
            let latest = state.latest_voice_settings().await.map_err(&refuse)?;
            if latest.speech_engine != voice.speech_engine
                || latest.speech_endpoint_url != voice.speech_endpoint_url
            {
                return Err(refuse(
                    "The speech settings changed, so Shale stopped reading. Choose Read aloud again to use the new ones."
                        .into(),
                ));
            }
            if restricted == *restriction.borrow() {
                break client;
            }
        };
        contacted.store(true, Ordering::SeqCst);
        let request = client.synthesize(passage, &voice.speech_model, &voice.speech_voice, cancel);
        let stays_local = client.stays_on_local_network();
        let wav = unless_local_only(restriction, stays_local, request)
            .await
            .ok_or_else(|| {
                refuse("Shale stopped reading, because you chose a local only preset.".into())
            })??;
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
        let listed = match state.resolve_audio_client(&endpoint_url, false).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::conversations::handle_set_conversation_selection;
    use crate::engine::settings::handle_select_preset;
    use crate::engine::tests::test_engine_state;

    #[tokio::test]
    async fn a_local_only_preset_stops_a_running_request_unless_it_stays_local() {
        let (sender, restriction) = watch::channel(false);
        assert_eq!(
            unless_local_only(&restriction, false, async { 1 }).await,
            Some(1)
        );

        let hosted = tokio::spawn({
            let restriction = restriction.clone();
            async move { unless_local_only(&restriction, false, std::future::pending::<()>()).await }
        });
        let (answer, answered) = oneshot::channel::<u8>();
        let local = tokio::spawn({
            let restriction = restriction.clone();
            async move { unless_local_only(&restriction, true, answered).await }
        });
        // Lets both requests start before the preset changes.
        tokio::task::yield_now().await;
        sender.send_replace(true);
        assert_eq!(hosted.await.expect("hosted request"), None);
        answer.send(7).expect("the local request still runs");
        assert_eq!(local.await.expect("local request"), Some(Ok(7)));
    }

    /// A long message must not send its remaining passages to a hosted endpoint.
    #[tokio::test]
    async fn choosing_a_local_only_preset_restricts_the_message_being_read_aloud() {
        let (state, _events) = test_engine_state();
        let read_aloud = || {
            let (sender, restricted) = watch::channel(false);
            state.with_voice_runs(|runs| {
                runs.read_aloud = Some(ReadAloudRun {
                    session_id: VoiceSessionId::new(),
                    cancel: CancellationToken::new(),
                    local_network_only: sender,
                });
            });
            restricted
        };
        let restricted = read_aloud();
        let presets = shale_core::builtin_presets();
        for preset in &presets {
            state.store.upsert_preset(preset).expect("save preset");
        }
        let id_of = |local_only| {
            presets
                .iter()
                .find(|preset| preset.is_local_only() == local_only)
                .expect("built-in preset")
                .id
        };

        handle_select_preset(&state, id_of(false)).await;
        assert!(!*restricted.borrow());
        handle_select_preset(&state, id_of(true)).await;
        assert!(*restricted.borrow());

        // A copy of "Local Private" on a compatible server has only the promise.
        let mut copy = presets
            .iter()
            .find(|preset| preset.id == shale_core::LOCAL_PRIVATE_PRESET_ID)
            .expect("Local Private")
            .clone();
        copy.id = shale_core::PresetId::new();
        copy.default_provider = Some(shale_core::ProviderKind::OpenAiCompatible);
        copy.default_params.local_only = true;
        assert!(!copy.is_local_only());
        state.store.upsert_preset(&copy).expect("save copy");
        let restricted = read_aloud();
        handle_select_preset(&state, copy.id).await;
        assert!(*restricted.borrow());

        // In a chat with a preset from its folder, the choice is stored in the chat only.
        let chat = shale_core::Conversation::new("Client");
        state.store.create_conversation(&chat).expect("save chat");
        let restricted = read_aloud();
        for local_only in [false, true] {
            let model = shale_core::ModelBinding {
                provider_id: None,
                provider: shale_core::ProviderKind::Ollama,
                model_id: "llama".into(),
                endpoint: None,
                scanned_url: None,
                chosen_by_user: true,
            };
            let params = shale_core::ModelParams {
                local_only,
                ..Default::default()
            };
            handle_set_conversation_selection(&state, chat.id, Some(copy.id), model, params).await;
            assert_eq!(*restricted.borrow(), local_only);
        }

        let hosted = "https://voice.example.com/v1";
        assert!(state.resolve_audio_client(hosted, true).await.is_err());
        assert!(state.resolve_audio_client(hosted, false).await.is_ok());
    }
}
