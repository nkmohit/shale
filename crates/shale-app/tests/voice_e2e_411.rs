//! End-to-end dictation and read-aloud tests: the engine runs against a fake audio
//! backend and a mock OpenAI-compatible audio server. Nothing opens a microphone
//! or plays sound.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use shale_app::{AudioBackend, AudioClip, AudioError, EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, AppPreferences, CoreEvent, DictationStatus, MessageId, ProviderConfig,
    ProviderKind, ReadAloudStatus, SecretKey, SecretStore, SpeechEngine, VoiceConfig,
    VoiceSessionId,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Records what the engine asked for instead of touching a device.
#[derive(Debug)]
struct FakeAudio {
    recording: AudioClip,
    recordings: AtomicUsize,
    spoken: Mutex<Vec<String>>,
    played: Mutex<Vec<AudioClip>>,
    /// When set, `speak` blocks until it is stopped.
    speak_forever: bool,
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
    ) -> Result<AudioClip, AudioError> {
        self.recordings.fetch_add(1, Ordering::SeqCst);
        on_started();
        wait_for(stop);
        Ok(self.recording.clone())
    }

    fn play(&self, clip: &AudioClip, _stop: &CancellationToken) -> Result<(), AudioError> {
        self.played.lock().expect("lock").push(clip.clone());
        Ok(())
    }

    fn speak(&self, text: &str, stop: &CancellationToken) -> Result<(), AudioError> {
        self.spoken.lock().expect("lock").push(text.to_owned());
        if self.speak_forever {
            wait_for(stop);
        }
        Ok(())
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
    events: mpsc::UnboundedReceiver<CoreEvent>,
    audio: Arc<FakeAudio>,
}

impl Harness {
    async fn start(audio: FakeAudio, voice: VoiceConfig) -> Self {
        let audio = Arc::new(audio);
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("store"));

        // A provider on the same base URL supplies the credential.
        if !voice.transcription_endpoint_url.is_empty() {
            let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
            provider.base_url = format!("{}/", voice.transcription_endpoint_url);
            provider.keychain_account = "provider:voice-test".into();
            store.upsert_provider_config(&provider).expect("provider");
            secrets
                .set("provider:voice-test", &SecretKey::new("voice-test-key"))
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
        harness.send(AppCommand::SavePreferences {
            preferences: AppPreferences {
                voice,
                ..AppPreferences::default()
            },
        });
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

    fn read_aloud(&self, content: &str) -> VoiceSessionId {
        let session_id = VoiceSessionId::new();
        self.send(AppCommand::ReadAloud {
            session_id,
            message_id: MessageId::new(),
            content: content.into(),
        });
        session_id
    }

    fn start_dictation(&self) -> VoiceSessionId {
        let session_id = VoiceSessionId::new();
        self.send(AppCommand::StartDictation { session_id });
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
    harness.send(AppCommand::StopDictation {
        session_id: VoiceSessionId::new(),
    });
    harness.send(AppCommand::StopDictation { session_id });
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

    // A new dictation replaces the one in progress.
    let replaced = harness.start_dictation();
    harness.dictation_status(replaced).await;
    let replacement = harness.start_dictation();
    assert_eq!(
        harness.dictation_status(replaced).await,
        DictationStatus::Cancelled
    );
    harness.send(AppCommand::CancelDictation {
        session_id: replacement,
    });

    for (samples, hint) in [(vec![0; 16_000], "silence"), (vec![9; 100], "too short")] {
        let mut harness = Harness::start(FakeAudio::new(samples), voice_at(&endpoint)).await;
        let session_id = harness.start_dictation();
        harness.dictation_status(session_id).await;
        harness.send(AppCommand::StopDictation { session_id });
        match harness.dictation_status(session_id).await {
            DictationStatus::Failed { error } => assert!(error.contains(hint), "{error}"),
            other => panic!("expected failure, got {other:?}"),
        }
    }
    assert!(requests.lock().expect("lock").is_empty());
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
