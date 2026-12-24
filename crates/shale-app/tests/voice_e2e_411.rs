//! End-to-end dictation and read-aloud tests: the engine runs against a fake audio
//! backend and a mock OpenAI-compatible audio server. Nothing opens a microphone
//! or plays sound.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use shale_app::{
    AudioBackend, AudioClip, AudioError, EngineConfig, EngineHandle, Recording, ShaleEngine,
};
use shale_core::{
    AppCommand, AppPreferences, AssistantPreset, CoreEvent, CoreResult, DictationStatus, MessageId,
    ProviderConfig, ProviderKind, ReadAloudStatus, SecretKey, SecretStore, SpeechEngine,
    VoiceConfig, VoiceSessionId, builtin_presets,
};
use shale_store::{MemorySecretStore, Store};
use tokio_util::sync::CancellationToken;

/// Keychain account of the provider whose key the voice endpoint uses.
const VOICE_ACCOUNT: &str = "provider:voice-test";

/// Records what the engine asked for instead of touching a device.
#[derive(Debug)]
struct FakeAudio {
    recording: AudioClip,
    recordings: AtomicUsize,
    spoken: Mutex<Vec<String>>,
    played: Mutex<Vec<AudioClip>>,
    /// When set, `speak` blocks until it is stopped.
    speak_forever: bool,
    /// When set, the recording ends by itself, with this device failure if any.
    ends_early: Option<Option<AudioError>>,
    /// When set, `play` blocks until this fires.
    hold_playback: Option<CancellationToken>,
    speaking: AtomicBool,
    /// Set when two sessions used the speech output at once. On Linux, stopping
    /// the first one would then silence the second.
    speech_overlapped: AtomicBool,
    screen_locked: AtomicBool,
    /// Seconds the clock is ahead, as after the computer slept that long.
    slept_secs: AtomicU64,
    clock_reads: AtomicUsize,
}

impl FakeAudio {
    fn new(samples: Vec<i16>) -> Self {
        Self {
            recording: AudioClip {
                sample_rate: 16_000,
                samples,
            },
            recordings: AtomicUsize::new(0),
            spoken: Mutex::default(),
            played: Mutex::default(),
            speak_forever: false,
            ends_early: None,
            hold_playback: None,
            speaking: AtomicBool::new(false),
            speech_overlapped: AtomicBool::new(false),
            screen_locked: AtomicBool::new(false),
            slept_secs: AtomicU64::new(0),
            clock_reads: AtomicUsize::new(0),
        }
    }
}

fn wait_for(stop: &CancellationToken) {
    while !stop.is_cancelled() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl AudioBackend for FakeAudio {
    fn record(
        &self,
        stop: &CancellationToken,
        on_started: &mut dyn FnMut(),
    ) -> Result<Recording, AudioError> {
        self.recordings.fetch_add(1, Ordering::SeqCst);
        on_started();
        let clip = self.recording.clone();
        match &self.ends_early {
            Some(Some(failure)) => return Recording::cut_short(clip, failure.clone()),
            Some(None) => {}
            None => wait_for(stop),
        }
        Ok(Recording::complete(clip))
    }

    fn play(&self, clip: &AudioClip, _stop: &CancellationToken) -> Result<(), AudioError> {
        self.played.lock().expect("lock").push(clip.clone());
        if let Some(release) = &self.hold_playback {
            wait_for(release);
        }
        Ok(())
    }

    fn speak(&self, text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
        if self.speaking.swap(true, Ordering::SeqCst) {
            self.speech_overlapped.store(true, Ordering::SeqCst);
        }
        self.spoken.lock().expect("lock").push(text.to_owned());
        if self.speak_forever {
            wait_for(stop);
            // Like `spd-say --cancel`, letting go of the device takes a moment.
            std::thread::sleep(Duration::from_millis(100));
        }
        self.speaking.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn is_screen_locked(&self) -> bool {
        self.screen_locked.load(Ordering::SeqCst)
    }

    fn wall_clock(&self) -> SystemTime {
        let time = SystemTime::now() + Duration::from_secs(self.slept_secs.load(Ordering::SeqCst));
        self.clock_reads.fetch_add(1, Ordering::SeqCst);
        time
    }
}

/// Requests seen by the mock server, as `(authorization, body)`.
type Requests = Arc<Mutex<Vec<(Option<String>, Vec<u8>)>>>;

fn capture(requests: &Requests, headers: &HeaderMap, body: &Bytes) {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    requests
        .lock()
        .expect("lock")
        .push((authorization, body.to_vec()));
}

/// Mock server that transcribes everything to one sentence and synthesizes a
/// two-sample WAV.
async fn spawn_audio_server() -> (String, Requests) {
    let requests = Requests::default();
    let app = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(
                |State(requests): State<Requests>, headers: HeaderMap, body: Bytes| async move {
                    capture(&requests, &headers, &body);
                    Json(json!({ "text": "Hello from my voice." }))
                },
            ),
        )
        .route(
            "/v1/audio/speech",
            post(
                |State(requests): State<Requests>, headers: HeaderMap, body: Bytes| async move {
                    capture(&requests, &headers, &body);
                    AudioClip {
                        sample_rate: 24_000,
                        samples: vec![5, 6],
                    }
                    .to_wav()
                },
            ),
        )
        .with_state(Arc::clone(&requests));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/v1"), requests)
}

struct Harness {
    handle: EngineHandle,
    events: shale_app::CoreEventReceiver,
    audio: Arc<FakeAudio>,
}

impl Harness {
    async fn start(audio: FakeAudio, voice: VoiceConfig) -> Self {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Store::open_in_memory(Arc::clone(&secrets)).expect("store");
        Self::start_with(audio, voice, store, secrets).await
    }

    async fn start_with(
        audio: FakeAudio,
        voice: VoiceConfig,
        store: Store,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        let audio = Arc::new(audio);
        let store = Arc::new(store);
        store.upsert_preset(&local_preset()).expect("preset");

        // A provider on the same base URL supplies the credential.
        if !voice.transcription_endpoint_url.is_empty() {
            let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
            provider.base_url = format!("{}/", voice.transcription_endpoint_url);
            provider.keychain_account = VOICE_ACCOUNT.into();
            store.upsert_provider_config(&provider).expect("provider");
            secrets
                .set(VOICE_ACCOUNT, &SecretKey::new("voice-test-key"))
                .expect("secret");
        }

        let backend: Arc<dyn AudioBackend> = Arc::clone(&audio) as Arc<dyn AudioBackend>;
        let (handle, events) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets,
            EngineConfig {
                auto_detect_local: false,
                rss_poll_interval: Duration::from_secs(60),
                ..EngineConfig::default()
            }
            .with_audio_backend(backend),
        );
        let mut harness = Self {
            handle,
            events,
            audio,
        };
        harness
            .next(|event| matches!(event, CoreEvent::PreferencesLoaded { .. }).then_some(()))
            .await;
        let expected = voice.clone();
        harness.save_voice(voice);
        harness
            .next(|event| match event {
                CoreEvent::PreferencesLoaded { preferences } if preferences.voice == expected => {
                    Some(())
                }
                _ => None,
            })
            .await;
        harness
    }

    fn send(&self, command: AppCommand) {
        self.handle.send(command).expect("send command");
    }

    async fn next<T>(&mut self, mut pick: impl FnMut(CoreEvent) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = self.events.recv().await.expect("event channel open");
                if let Some(value) = pick(event) {
                    return value;
                }
            }
        })
        .await
        .expect("timed out waiting for event")
    }

    async fn dictation_status(&mut self, session: VoiceSessionId) -> DictationStatus {
        self.next(|event| match event {
            CoreEvent::DictationUpdated { session_id, status } if session_id == session => {
                Some(status)
            }
            // Dictation fills the draft; it must never send a message.
            CoreEvent::MessageAdded { .. } => panic!("dictation sent a message"),
            _ => None,
        })
        .await
    }

    async fn read_aloud_status(&mut self, session: VoiceSessionId) -> ReadAloudStatus {
        self.next(|event| match event {
            CoreEvent::ReadAloudUpdated {
                session_id, status, ..
            } if session_id == session => Some(status),
            _ => None,
        })
        .await
    }

    /// Saves other voice settings, without waiting for the engine to apply them.
    fn save_voice(&self, voice: VoiceConfig) {
        self.send(AppCommand::SaveVoiceSettings { voice });
    }

    fn stop_dictation(&self, session_id: VoiceSessionId, local_network_only: bool) {
        self.send(AppCommand::StopDictation {
            session_id,
            local_network_only,
        });
    }

    /// Finishes the dictation and expects it to be kept for the reason `hint`.
    async fn stop_and_expect_kept(&mut self, session: VoiceSessionId, local: bool, hint: &str) {
        self.stop_dictation(session, local);
        self.expect_kept(session, hint).await;
    }

    async fn stop_and_get_reason(&mut self, session: VoiceSessionId, local: bool) -> String {
        self.stop_dictation(session, local);
        match self.dictation_status(session).await {
            DictationStatus::Interrupted { reason } => reason,
            other => panic!("expected the recording to be kept, got {other:?}"),
        }
    }

    async fn expect_kept(&mut self, session: VoiceSessionId, hint: &str) {
        match self.dictation_status(session).await {
            DictationStatus::Interrupted { reason } => assert!(reason.contains(hint), "{reason}"),
            other => panic!("expected the recording to be kept, got {other:?}"),
        }
    }

    async fn stop_and_expect_transcript(&mut self, session: VoiceSessionId, local: bool) {
        self.stop_dictation(session, local);
        assert_eq!(
            self.dictation_status(session).await,
            DictationStatus::Transcribing
        );
        assert!(matches!(
            self.dictation_status(session).await,
            DictationStatus::Completed { .. }
        ));
    }

    fn read_aloud(&self, content: &str) -> VoiceSessionId {
        self.read_aloud_with_preset(content, false)
    }

    fn read_aloud_with_preset(&self, content: &str, local_network_only: bool) -> VoiceSessionId {
        let session_id = VoiceSessionId::new();
        self.send(AppCommand::ReadAloud {
            session_id,
            message_id: MessageId::new(),
            content: content.into(),
            local_network_only,
        });
        session_id
    }

    fn start_dictation(&self) -> VoiceSessionId {
        self.start_dictation_with_preset(false)
    }

    fn start_dictation_with_preset(&self, local_network_only: bool) -> VoiceSessionId {
        let session_id = VoiceSessionId::new();
        self.send(AppCommand::StartDictation {
            session_id,
            local_network_only,
        });
        session_id
    }
}

fn voice_at(endpoint: &str) -> VoiceConfig {
    VoiceConfig {
        transcription_endpoint_url: endpoint.into(),
        ..VoiceConfig::default()
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[tokio::test]
async fn dictation_records_uploads_and_returns_text_without_sending() {
    let (endpoint, requests) = spawn_audio_server().await;
    let mut harness = Harness::start(FakeAudio::new(vec![321; 16_000]), voice_at(&endpoint)).await;

    let session_id = harness.start_dictation();
    assert_eq!(
        harness.dictation_status(session_id).await,
        DictationStatus::Recording
    );
    assert!(requests.lock().expect("lock").is_empty());

    // A stale id must not end someone else's recording.
    harness.stop_dictation(VoiceSessionId::new(), false);
    harness.stop_dictation(session_id, false);
    assert_eq!(
        harness.dictation_status(session_id).await,
        DictationStatus::Transcribing
    );
    assert_eq!(
        harness.dictation_status(session_id).await,
        DictationStatus::Completed {
            text: "Hello from my voice.".into()
        }
    );

    let requests = requests.lock().expect("lock");
    assert_eq!(requests.len(), 1);
    let (authorization, body) = &requests[0];
    assert_eq!(authorization.as_deref(), Some("Bearer voice-test-key"));
    assert!(contains(body, &harness.audio.recording.to_wav()));
    assert!(contains(body, b"whisper-1"));
}

#[tokio::test]
async fn cancelled_silent_and_short_recordings_are_never_uploaded() {
    let (endpoint, requests) = spawn_audio_server().await;
    let mut harness = Harness::start(FakeAudio::new(vec![321; 16_000]), voice_at(&endpoint)).await;
    let cancelled = harness.start_dictation();
    harness.dictation_status(cancelled).await;
    harness.send(AppCommand::CancelDictation {
        session_id: cancelled,
    });
    assert_eq!(
        harness.dictation_status(cancelled).await,
        DictationStatus::Cancelled
    );

    // A dictation in another window must not throw this recording away.
    let first = harness.start_dictation();
    harness.dictation_status(first).await;
    let second = harness.start_dictation();
    assert!(matches!(
        harness.dictation_status(second).await,
        DictationStatus::Failed { .. }
    ));
    harness.send(AppCommand::CancelDictation { session_id: first });
    assert_eq!(
        harness.dictation_status(first).await,
        DictationStatus::Cancelled
    );
    // A window that missed the end of its session gets an answer.
    harness.send(AppCommand::CancelDictation { session_id: first });
    assert_eq!(
        harness.dictation_status(first).await,
        DictationStatus::Cancelled
    );

    for (samples, hint) in [(vec![0; 16_000], "silence"), (vec![9; 100], "too short")] {
        let mut harness = Harness::start(FakeAudio::new(samples), voice_at(&endpoint)).await;
        let session_id = harness.start_dictation();
        harness.dictation_status(session_id).await;
        harness.stop_dictation(session_id, false);
        match harness.dictation_status(session_id).await {
            DictationStatus::Failed { error } => assert!(error.contains(hint), "{error}"),
            other => panic!("expected failure, got {other:?}"),
        }
    }
    assert!(requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn an_interrupted_recording_is_kept_until_the_user_decides() {
    let unplugged = AudioError::new("The microphone was unplugged.");
    for (failure, hint) in [(Some(unplugged), "unplugged"), (None, "10 minutes")] {
        let (endpoint, requests) = spawn_audio_server().await;
        let mut audio = FakeAudio::new(vec![321; 16_000]);
        audio.ends_early = Some(failure);
        let mut harness = Harness::start(audio, voice_at(&endpoint)).await;

        let discarded = harness.start_dictation();
        harness.dictation_status(discarded).await;
        match harness.dictation_status(discarded).await {
            DictationStatus::Interrupted { reason } => assert!(reason.contains(hint), "{reason}"),
            other => panic!("expected an interruption, got {other:?}"),
        }
        harness.send(AppCommand::CancelDictation {
            session_id: discarded,
        });
        assert_eq!(
            harness.dictation_status(discarded).await,
            DictationStatus::Cancelled
        );
        assert!(
            requests.lock().expect("lock").is_empty(),
            "nothing is uploaded unless the user finishes the recording"
        );

        let kept = harness.start_dictation();
        harness.dictation_status(kept).await;
        harness.dictation_status(kept).await;
        harness.stop_dictation(kept, false);
        assert_eq!(
            harness.dictation_status(kept).await,
            DictationStatus::Transcribing
        );
        assert!(matches!(
            harness.dictation_status(kept).await,
            DictationStatus::Completed { .. }
        ));
        let requests = requests.lock().expect("lock");
        assert_eq!(requests.len(), 1);
        assert!(contains(&requests[0].1, &harness.audio.recording.to_wav()));
    }
}

#[tokio::test]
async fn speech_and_an_open_microphone_never_overlap() {
    let mut audio = FakeAudio::new(vec![321; 16_000]);
    audio.speak_forever = true;
    // Discarded before any upload, so nothing has to listen here.
    let mut harness = Harness::start(audio, voice_at("http://127.0.0.1:9/v1")).await;

    let reading = harness.read_aloud("Spoken before");
    harness.read_aloud_status(reading).await;
    let dictation = harness.start_dictation();
    assert_eq!(
        harness.read_aloud_status(reading).await,
        ReadAloudStatus::Finished
    );

    let refused = harness.read_aloud("Spoken during");
    match harness.read_aloud_status(refused).await {
        ReadAloudStatus::Failed { error } => assert!(error.contains("microphone"), "{error}"),
        other => panic!("expected a refusal, got {other:?}"),
    }

    harness.send(AppCommand::CancelDictation {
        session_id: dictation,
    });
    let after = harness.read_aloud("Spoken after");
    assert_eq!(
        harness.read_aloud_status(after).await,
        ReadAloudStatus::Speaking
    );
    harness.send(AppCommand::StopReadAloud { session_id: after });
    harness.read_aloud_status(after).await;
    let spoken = harness.audio.spoken.lock().expect("lock");
    assert!(
        spoken.iter().all(|text| !text.contains("during")),
        "{spoken:?}"
    );
}

#[tokio::test]
async fn dictation_without_a_usable_endpoint_never_opens_the_microphone() {
    for endpoint in ["", "not a url"] {
        let mut harness = Harness::start(
            FakeAudio::new(vec![1; 16_000]),
            VoiceConfig {
                transcription_endpoint_url: endpoint.into(),
                ..VoiceConfig::default()
            },
        )
        .await;
        let session_id = harness.start_dictation();
        assert!(matches!(
            harness.dictation_status(session_id).await,
            DictationStatus::Failed { .. }
        ));
        assert_eq!(harness.audio.recordings.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn read_aloud_uses_system_voice_and_stops_on_request() {
    let mut audio = FakeAudio::new(Vec::new());
    audio.speak_forever = true;
    let mut harness = Harness::start(audio, VoiceConfig::default()).await;

    let first = harness.read_aloud("# Title\n\n**Bold** text\n\n```sh\nrm -rf x\n```");
    assert_eq!(
        harness.read_aloud_status(first).await,
        ReadAloudStatus::Speaking
    );
    // Another message replaces the first one.
    let second = harness.read_aloud("Second");
    assert_eq!(
        harness.read_aloud_status(first).await,
        ReadAloudStatus::Finished
    );
    harness.send(AppCommand::StopReadAloud { session_id: second });
    harness
        .next(|event| match event {
            CoreEvent::ReadAloudUpdated {
                session_id,
                status: ReadAloudStatus::Finished,
                ..
            } if session_id == second => Some(()),
            _ => None,
        })
        .await;

    let spoken = harness.audio.spoken.lock().expect("lock");
    for text in spoken.iter() {
        assert!(!text.contains("rm -rf") && !text.contains('*'), "{text}");
    }
}

#[tokio::test]
async fn read_aloud_through_an_endpoint_plays_every_passage_in_order() {
    let (endpoint, requests) = spawn_audio_server().await;
    let voice = VoiceConfig {
        speech_engine: SpeechEngine::Endpoint,
        speech_endpoint_url: endpoint,
        ..VoiceConfig::default()
    };
    let mut harness = Harness::start(FakeAudio::new(Vec::new()), voice).await;
    let content = format!("First.\n{}\nLast.", "word ".repeat(1_000));
    let session_id = harness.read_aloud(&content);
    assert_eq!(
        harness.read_aloud_status(session_id).await,
        ReadAloudStatus::Speaking
    );
    assert_eq!(
        harness.read_aloud_status(session_id).await,
        ReadAloudStatus::Finished
    );

    let requests = requests.lock().expect("lock");
    assert!(requests.len() > 1);
    assert!(contains(&requests[0].1, b"First."));
    assert!(contains(&requests[requests.len() - 1].1, b"Last."));
    let played = harness.audio.played.lock().expect("lock");
    assert_eq!(played.len(), requests.len());
    assert!(played.iter().all(|clip| clip.samples == [5, 6]));
    assert!(harness.audio.spoken.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn read_aloud_reports_messages_without_speakable_text() {
    let mut harness = Harness::start(FakeAudio::new(Vec::new()), VoiceConfig::default()).await;
    let session_id = harness.read_aloud("---\n");
    harness.read_aloud_status(session_id).await;
    assert!(matches!(
        harness.read_aloud_status(session_id).await,
        ReadAloudStatus::Failed { .. }
    ));
}

#[tokio::test]
async fn a_changed_or_cleared_endpoint_keeps_the_recording_and_asks() {
    // The change arrives while recording, or while a kept recording waits.
    for ends_early in [None, Some(None)] {
        let (old, old_requests) = spawn_audio_server().await;
        let (new, new_requests) = spawn_audio_server().await;
        let kept_before = ends_early.is_some();
        let mut audio = FakeAudio::new(vec![321; 16_000]);
        audio.ends_early = ends_early;
        let mut harness = Harness::start(audio, voice_at(&old)).await;

        let changed = harness.start_dictation();
        harness.dictation_status(changed).await;
        if kept_before {
            harness.expect_kept(changed, "10 minutes").await;
        }
        harness.save_voice(voice_at(&new));
        harness.stop_and_expect_kept(changed, false, &new).await;
        assert!(new_requests.lock().expect("lock").is_empty());
        // The user was told about the new endpoint and goes on.
        harness.stop_and_expect_transcript(changed, false).await;
        assert_eq!(new_requests.lock().expect("lock").len(), 1);

        harness.save_voice(voice_at(&old));
        let cleared = harness.start_dictation();
        harness.dictation_status(cleared).await;
        if kept_before {
            harness.expect_kept(cleared, "10 minutes").await;
        }
        harness.save_voice(VoiceConfig::default());
        harness
            .stop_and_expect_kept(cleared, false, "no transcription endpoint")
            .await;
        harness.save_voice(voice_at(&new));
        harness.stop_and_expect_transcript(cleared, false).await;

        let new_requests = new_requests.lock().expect("lock");
        assert_eq!(new_requests.len(), 2);
        assert!(contains(
            &new_requests[1].1,
            &harness.audio.recording.to_wav()
        ));
        assert!(old_requests.lock().expect("lock").is_empty());
    }
}

#[tokio::test]
async fn a_failed_transcription_keeps_the_recording() {
    let (endpoint, requests) = spawn_audio_server().await;
    // A server without this path answers 404.
    let wrong = endpoint.replace("/v1", "/wrong");
    let mut harness = Harness::start(FakeAudio::new(vec![321; 16_000]), voice_at(&wrong)).await;
    let session_id = harness.start_dictation();
    harness.dictation_status(session_id).await;
    harness.stop_dictation(session_id, false);
    assert_eq!(
        harness.dictation_status(session_id).await,
        DictationStatus::Transcribing
    );
    // From now on, no message may sound as if the recording never left.
    let reached = format!("may already have reached {wrong}.");
    harness.expect_kept(session_id, &reached).await;
    harness.save_voice(voice_at("http://127.0.0.1:9/v1"));
    let reason = harness.stop_and_get_reason(session_id, false).await;
    assert!(reason.contains("is now http://127.0.0.1:9/v1"), "{reason}");
    assert!(reason.contains(&reached), "{reason}");
    harness.save_voice(voice_at(HOSTED_ENDPOINT));
    match harness.stop_and_get_reason(session_id, true).await {
        reason if reason.contains("local only") => assert!(reason.contains(&reached), "{reason}"),
        reason => panic!("expected a refusal, got {reason}"),
    }

    harness.save_voice(voice_at(&endpoint));
    // Asked before, so the user already knows that the endpoint is a new one.
    harness.stop_and_expect_transcript(session_id, false).await;
    assert_eq!(requests.lock().expect("lock").len(), 1);
}

/// Never contacted: every use in these tests has to be refused.
const HOSTED_ENDPOINT: &str = "https://voice.example.com/v1";

#[tokio::test]
async fn a_local_only_preset_never_dictates_to_a_hosted_endpoint() {
    let (local, requests) = spawn_audio_server().await;
    let mut harness =
        Harness::start(FakeAudio::new(vec![321; 16_000]), voice_at(HOSTED_ENDPOINT)).await;

    let refused = harness.start_dictation_with_preset(true);
    match harness.dictation_status(refused).await {
        DictationStatus::Failed { error } => assert!(error.contains("local only"), "{error}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(harness.audio.recordings.load(Ordering::SeqCst), 0);

    // The preset becomes active during the recording.
    let session_id = harness.start_dictation();
    harness.dictation_status(session_id).await;
    harness
        .stop_and_expect_kept(session_id, true, "local only")
        .await;
    harness.save_voice(voice_at(&local));
    harness.stop_and_expect_transcript(session_id, true).await;
    assert_eq!(requests.lock().expect("lock").len(), 1);
}

fn local_preset() -> AssistantPreset {
    builtin_presets()
        .into_iter()
        .find(AssistantPreset::is_local_only)
        .expect("a built-in local preset")
}

/// Makes every write of a setting fail, as a full disk would, or allows them again.
fn fail_settings_writes(database: &Path, fail: bool) {
    let sql = if fail {
        "CREATE TRIGGER fail_insert BEFORE INSERT ON app_settings
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;
         CREATE TRIGGER fail_update BEFORE UPDATE ON app_settings
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;"
    } else {
        "DROP TRIGGER fail_insert; DROP TRIGGER fail_update;"
    };
    let connection = rusqlite::Connection::open(database).expect("open database");
    connection
        .busy_timeout(Duration::from_secs(5))
        .expect("busy timeout");
    connection.execute_batch(sql).expect("change triggers");
}

/// Waits before it returns the voice key, like a keychain that asks the user first.
///
/// The engine also checks at startup which keys exist. Those checks can still run when
/// the dictation ends, so they never wait and never count as `asking`.
#[derive(Default)]
struct AskingSecretStore {
    secrets: MemorySecretStore,
    /// When set, reading waits until this fires.
    answer: Mutex<Option<CancellationToken>>,
    asking: AtomicBool,
}

impl SecretStore for AskingSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        let answer = self.answer.lock().expect("lock").clone();
        if account == VOICE_ACCOUNT
            && let Some(answer) = answer
        {
            self.asking.store(true, Ordering::SeqCst);
            wait_for(&answer);
        }
        self.secrets.get(account)
    }

    fn has(&self, account: &str) -> CoreResult<bool> {
        self.secrets.has(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.secrets.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.secrets.delete(account)
    }
}

#[tokio::test]
async fn a_local_only_preset_chosen_during_a_keychain_question_stops_the_upload() {
    // The window shows the preset as active even when saving that choice fails.
    for save_fails in [false, true] {
        let folder = tempfile::tempdir().expect("temp dir");
        let database = folder.path().join("shale.db");
        let asking = Arc::new(AskingSecretStore::default());
        let secrets: Arc<dyn SecretStore> = Arc::clone(&asking) as Arc<dyn SecretStore>;
        let store = Store::open(&database, Arc::clone(&secrets)).expect("store");
        let audio = FakeAudio::new(vec![321; 16_000]);
        let mut harness =
            Harness::start_with(audio, voice_at(HOSTED_ENDPOINT), store, secrets).await;

        let session_id = harness.start_dictation();
        assert_eq!(
            harness.dictation_status(session_id).await,
            DictationStatus::Recording
        );
        let answer = CancellationToken::new();
        // Without an answer, a failed check would leave the test hanging.
        let _answer_on_failure = answer.clone().drop_guard();
        *asking.answer.lock().expect("lock") = Some(answer.clone());
        asking.asking.store(false, Ordering::SeqCst);
        harness.stop_dictation(session_id, false);
        wait_until(|| asking.asking.load(Ordering::SeqCst)).await;

        if save_fails {
            fail_settings_writes(&database, true);
        }
        let preset_id = local_preset().id;
        harness.send(AppCommand::SelectPreset { preset_id });
        harness
            .next(|event| match event {
                CoreEvent::PresetsUpdated {
                    active_preset_id, ..
                } => (!save_fails && active_preset_id == Some(preset_id)).then_some(()),
                CoreEvent::Notification { title, .. } => {
                    (save_fails && title == "Preset Error").then_some(())
                }
                CoreEvent::DictationUpdated { status, .. } => {
                    panic!("the dictation did not wait for the keychain: {status:?}")
                }
                _ => None,
            })
            .await;
        answer.cancel();
        // Not `Transcribing`: the hosted endpoint is never contacted.
        harness.expect_kept(session_id, "local only").await;
    }
}

/// Counts requests that arrived, and holds their answers until told.
type HeldRequests = (Arc<AtomicUsize>, CancellationToken);

async fn hold_request((arrived, answer): HeldRequests) {
    arrived.fetch_add(1, Ordering::SeqCst);
    answer.cancelled().await;
}

#[tokio::test]
async fn choosing_a_local_only_preset_leaves_requests_to_this_computer_alone() {
    let held: HeldRequests = Default::default();
    let app = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(|State(held): State<HeldRequests>| async move {
                hold_request(held).await;
                Json(json!({ "text": "Still here." }))
            }),
        )
        .route(
            "/v1/audio/speech",
            post(|State(held): State<HeldRequests>| async move {
                hold_request(held).await;
                AudioClip {
                    sample_rate: 24_000,
                    samples: vec![5, 6],
                }
                .to_wav()
            }),
        )
        .with_state(held.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let endpoint = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let voice = VoiceConfig {
        transcription_endpoint_url: endpoint.clone(),
        ..speech_at(&endpoint)
    };
    let mut harness = Harness::start(FakeAudio::new(vec![321; 16_000]), voice).await;

    let session_id = harness.start_dictation();
    harness.dictation_status(session_id).await;
    harness.stop_dictation(session_id, false);
    assert_eq!(
        harness.dictation_status(session_id).await,
        DictationStatus::Transcribing
    );
    let reading = harness.read_aloud("Read by this computer");
    let (arrived, answer) = held;
    wait_until(|| arrived.load(Ordering::SeqCst) == 2).await;
    let preset_id = local_preset().id;
    harness.send(AppCommand::SelectPreset { preset_id });
    harness
        .next(|event| {
            matches!(event, CoreEvent::PresetsUpdated { active_preset_id, .. }
                if active_preset_id == Some(preset_id))
            .then_some(())
        })
        .await;
    answer.cancel();
    // Both end in any order.
    let (mut text, mut read) = (None, None);
    while text.is_none() || read.is_none() {
        harness
            .next(|event| match event {
                CoreEvent::DictationUpdated {
                    session_id: id,
                    status,
                } if id == session_id => {
                    text = Some(status);
                    Some(())
                }
                CoreEvent::ReadAloudUpdated {
                    session_id: id,
                    status,
                    ..
                } if id == reading && status != ReadAloudStatus::Speaking => {
                    read = Some(status);
                    Some(())
                }
                _ => None,
            })
            .await;
    }
    assert_eq!(
        text,
        Some(DictationStatus::Completed {
            text: "Still here.".into()
        })
    );
    assert_eq!(read, Some(ReadAloudStatus::Finished));
    assert_eq!(harness.audio.played.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn locking_the_screen_or_sleep_closes_the_microphone_and_keeps_the_recording() {
    for (locks, hint) in [(true, "locked"), (false, "asleep")] {
        let (endpoint, requests) = spawn_audio_server().await;
        let mut harness =
            Harness::start(FakeAudio::new(vec![321; 16_000]), voice_at(&endpoint)).await;
        let session_id = harness.start_dictation();
        assert_eq!(
            harness.dictation_status(session_id).await,
            DictationStatus::Recording
        );
        // The watch first notes whether the screen is locked, then the time.
        let audio = Arc::clone(&harness.audio);
        wait_until(|| audio.clock_reads.load(Ordering::SeqCst) > 0).await;
        if locks {
            harness.audio.screen_locked.store(true, Ordering::SeqCst);
        } else {
            harness.audio.slept_secs.store(60, Ordering::SeqCst);
        }
        // The fake recorder returns only when it is told to close the device.
        harness.expect_kept(session_id, hint).await;
        assert!(requests.lock().expect("lock").is_empty());
        harness.stop_and_expect_transcript(session_id, false).await;
        assert_eq!(requests.lock().expect("lock").len(), 1);
    }
}

#[tokio::test]
async fn no_later_save_lets_the_old_service_back_in() {
    let (old, old_requests) = spawn_audio_server().await;
    let (new, new_requests) = spawn_audio_server().await;
    let folder = tempfile::tempdir().expect("temp dir");
    let database = folder.path().join("shale.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(&database, Arc::clone(&secrets)).expect("store");
    let both = |endpoint: &str| VoiceConfig {
        transcription_endpoint_url: endpoint.into(),
        ..speech_at(endpoint)
    };
    let audio = FakeAudio::new(vec![321; 16_000]);
    let mut harness = Harness::start_with(audio, both(&old), store, secrets).await;
    let change_budget = AppCommand::UpdateMonthlyBudget {
        monthly_budget_usd: 12.0,
        warning_pct: None,
        confirm_over_budget: None,
    };
    // A second window that still shows the old service saves something else.
    let outdated_window = AppCommand::SavePreferences {
        preferences: AppPreferences {
            voice: both(&old),
            ..AppPreferences::default()
        },
        base: None,
    };

    let session_id = harness.start_dictation();
    harness.dictation_status(session_id).await;
    fail_settings_writes(&database, true);
    harness.save_voice(both(&new));
    for later_save in [change_budget.clone(), outdated_window.clone()] {
        harness.send(later_save);
        harness
            .stop_and_expect_kept(session_id, false, "is not saved")
            .await;
        let reading = harness.read_aloud("Not for the old service");
        harness.read_aloud_status(reading).await;
        match harness.read_aloud_status(reading).await {
            ReadAloudStatus::Failed { error } => {
                assert!(error.contains("is not saved"), "{error}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    // When a later save works, it stores the user's choice, not the old settings.
    fail_settings_writes(&database, false);
    for later_save in [change_budget, outdated_window] {
        harness.send(later_save);
        harness
            .next(|event| match event {
                CoreEvent::PreferencesLoaded { preferences } => {
                    assert_eq!(preferences.voice, both(&new));
                    Some(())
                }
                _ => None,
            })
            .await;
    }
    harness.stop_and_expect_kept(session_id, false, &new).await;
    harness.stop_and_expect_transcript(session_id, false).await;
    assert_eq!(new_requests.lock().expect("lock").len(), 1);
    assert!(old_requests.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_failed_save_of_the_voice_settings_stops_the_use_of_the_old_ones() {
    let (old, old_requests) = spawn_audio_server().await;
    let (new, new_requests) = spawn_audio_server().await;
    let folder = tempfile::tempdir().expect("temp dir");
    let database = folder.path().join("shale.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(&database, Arc::clone(&secrets)).expect("store");
    let both = |endpoint: &str| VoiceConfig {
        transcription_endpoint_url: endpoint.into(),
        ..speech_at(endpoint)
    };
    let audio = FakeAudio::new(vec![321; 16_000]);
    let mut harness = Harness::start_with(audio, both(&old), store, secrets).await;

    let session_id = harness.start_dictation();
    harness.dictation_status(session_id).await;
    fail_settings_writes(&database, true);
    harness.save_voice(both(&new));
    harness
        .stop_and_expect_kept(session_id, false, "is not saved")
        .await;
    let reading = harness.read_aloud("Not for the old service");
    harness.read_aloud_status(reading).await;
    match harness.read_aloud_status(reading).await {
        ReadAloudStatus::Failed { error } => {
            assert!(error.contains("is not saved"), "{error}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(new_requests.lock().expect("lock").is_empty());

    // Once a save works, the user is asked about the new endpoint as usual.
    fail_settings_writes(&database, false);
    harness.save_voice(both(&new));
    harness.stop_and_expect_kept(session_id, false, &new).await;
    harness.stop_and_expect_transcript(session_id, false).await;
    assert_eq!(new_requests.lock().expect("lock").len(), 1);
    assert!(old_requests.lock().expect("lock").is_empty());
}

fn speech_at(endpoint: &str) -> VoiceConfig {
    VoiceConfig {
        speech_engine: SpeechEngine::Endpoint,
        speech_endpoint_url: endpoint.into(),
        ..VoiceConfig::default()
    }
}

#[tokio::test]
async fn a_local_only_preset_reads_aloud_only_through_local_endpoints() {
    let (local, requests) = spawn_audio_server().await;
    let mut harness = Harness::start(FakeAudio::new(Vec::new()), speech_at(HOSTED_ENDPOINT)).await;
    let refused = harness.read_aloud_with_preset("Private", true);
    harness.read_aloud_status(refused).await;
    match harness.read_aloud_status(refused).await {
        ReadAloudStatus::Failed { error } => assert!(error.contains("local only"), "{error}"),
        other => panic!("expected a refusal, got {other:?}"),
    }

    harness.save_voice(speech_at(&local));
    let allowed = harness.read_aloud_with_preset("Private", true);
    harness.read_aloud_status(allowed).await;
    assert_eq!(
        harness.read_aloud_status(allowed).await,
        ReadAloudStatus::Finished
    );
    assert_eq!(requests.lock().expect("lock").len(), 1);
}

#[tokio::test]
async fn reading_aloud_stops_when_the_speech_endpoint_is_turned_off() {
    let (endpoint, requests) = spawn_audio_server().await;
    let release = CancellationToken::new();
    let mut audio = FakeAudio::new(Vec::new());
    audio.hold_playback = Some(release.clone());
    let mut harness = Harness::start(audio, speech_at(&endpoint)).await;

    // Three passages: the second is fetched while the first one plays.
    let session_id = harness.read_aloud(&"word ".repeat(2_000));
    harness.read_aloud_status(session_id).await;
    wait_until(|| requests.lock().expect("lock").len() == 2).await;
    harness.save_voice(VoiceConfig::default());
    harness
        .next(|event| {
            matches!(event, CoreEvent::PreferencesLoaded { preferences }
                if preferences.voice == VoiceConfig::default())
            .then_some(())
        })
        .await;
    release.cancel();
    match harness.read_aloud_status(session_id).await {
        ReadAloudStatus::Failed { error } => {
            assert!(error.contains("changed"), "{error}");
            assert!(error.contains("may already have reached"), "{error}");
        }
        other => panic!("expected reading to stop, got {other:?}"),
    }
    assert_eq!(requests.lock().expect("lock").len(), 2);
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting");
}

#[tokio::test]
async fn the_next_message_waits_until_the_previous_one_let_go_of_the_speech_output() {
    let mut audio = FakeAudio::new(Vec::new());
    audio.speak_forever = true;
    let mut harness = Harness::start(audio, VoiceConfig::default()).await;
    let audio = Arc::clone(&harness.audio);
    let spoken = |count| {
        let audio = Arc::clone(&audio);
        wait_until(move || audio.spoken.lock().expect("lock").len() == count)
    };

    harness.read_aloud("First");
    spoken(1).await;
    // The second is replaced while it still waits, so it is never spoken.
    harness.read_aloud("Second");
    let third = harness.read_aloud("Third");
    spoken(2).await;
    assert!(!audio.speech_overlapped.load(Ordering::SeqCst));
    assert_eq!(*audio.spoken.lock().expect("lock"), ["First", "Third"]);

    harness.send(AppCommand::StopReadAloud { session_id: third });
    harness.read_aloud_status(third).await;
    assert_eq!(
        harness.read_aloud_status(third).await,
        ReadAloudStatus::Finished
    );
}
