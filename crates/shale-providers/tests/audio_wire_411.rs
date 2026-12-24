//! Wire tests for `OpenAiAudioClient` against a local mock of the OpenAI audio API.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use shale_core::provider::SecretKey;
use shale_core::voice::AudioCapability;
use shale_providers::{HttpClientPool, OpenAiAudioClient, ProviderError};
use tokio_util::sync::CancellationToken;

/// Headers and body of the last request.
type Captured = Arc<Mutex<Option<(HeaderMap, Vec<u8>)>>>;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/v1")
}

fn client(endpoint: &str) -> OpenAiAudioClient {
    OpenAiAudioClient::new_with_pool(
        endpoint,
        Some(SecretKey::new("test-audio-secret")),
        &HttpClientPool::new(),
    )
    .expect("client")
}

#[tokio::test]
async fn transcription_uploads_multipart_wav_with_model_and_language() {
    let captured = Captured::default();
    let app = Router::new()
        .route(
            "/v1/audio/transcriptions",
            post(
                |State(captured): State<Captured>, headers: HeaderMap, body: Bytes| async move {
                    *captured.lock().expect("lock") = Some((headers, body.to_vec()));
                    Json(json!({ "text": "  Hello there. " }))
                },
            ),
        )
        .with_state(Arc::clone(&captured));
    let endpoint = serve(app).await;
    let wav = b"RIFF\r\n--\0\xFFaudio";

    // A pasted operation URL must work the same as the base URL.
    let text = client(&format!("{endpoint}/audio/transcriptions"))
        .transcribe(wav, "whisper-1", Some("en"), &CancellationToken::new())
        .await
        .expect("transcribe");
    assert_eq!(text, "Hello there.");

    let (headers, body) = captured.lock().expect("lock").take().expect("request");
    assert_eq!(headers["authorization"], "Bearer test-audio-secret");
    let boundary = headers["content-type"]
        .to_str()
        .expect("ascii")
        .strip_prefix("multipart/form-data; boundary=")
        .expect("multipart content type")
        .to_owned();

    let mut expected = Vec::new();
    for (name, value) in [
        ("model", "whisper-1"),
        ("response_format", "json"),
        ("language", "en"),
    ] {
        expected.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    expected.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
            .as_bytes(),
    );
    expected.extend_from_slice(wav);
    expected.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    assert_eq!(body, expected);
}

#[tokio::test]
async fn transcription_errors_and_cancellation_are_clean() {
    let app = Router::new().route(
        "/v1/audio/transcriptions",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                "bad key test-audio-secret for this account",
            )
        }),
    );
    let endpoint = serve(app).await;
    let err = client(&endpoint)
        .transcribe(b"wav", "whisper-1", None, &CancellationToken::new())
        .await
        .expect_err("unauthorized");
    assert!(!err.to_string().contains("test-audio-secret"), "{err}");

    let app = Router::new().route(
        "/v1/audio/transcriptions",
        post(|| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Json(json!({ "text": "late" }))
        }),
    );
    let endpoint = serve(app).await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        trigger.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        client(&endpoint).transcribe(b"wav", "whisper-1", None, &cancel),
    )
    .await
    .expect("cancellation must not wait for the server");
    assert!(matches!(result, Err(ProviderError::Cancelled)));
}

#[tokio::test]
async fn speech_requests_wav_and_model_listing_is_filtered_by_capability() {
    let captured = Captured::default();
    let app = Router::new()
        .route(
            "/v1/audio/speech",
            post(
                |State(captured): State<Captured>, headers: HeaderMap, body: Bytes| async move {
                    *captured.lock().expect("lock") = Some((headers, body.to_vec()));
                    b"RIFFaudio".to_vec()
                },
            ),
        )
        .route(
            "/v1/models",
            get(|| async {
                Json(json!({ "data": [
                    { "id": "whisper-1" },
                    { "id": "gpt-4o" },
                    { "id": "tts-1" },
                    { "id": "gpt-4o-mini-tts" }
                ]}))
            }),
        )
        .with_state(Arc::clone(&captured));
    let endpoint = serve(app).await;
    let client = client(&endpoint);
    let cancel = CancellationToken::new();

    let audio = client
        .synthesize("Hi \"you\"", "gpt-4o-mini-tts", "alloy", &cancel)
        .await
        .expect("synthesize");
    assert_eq!(audio, b"RIFFaudio");
    let (_, body) = captured.lock().expect("lock").take().expect("request");
    let body: Value = serde_json::from_slice(&body).expect("json body");
    assert_eq!(
        body,
        json!({ "model": "gpt-4o-mini-tts", "voice": "alloy", "input": "Hi \"you\"", "response_format": "wav" })
    );

    let speech = client.list_models(AudioCapability::Speech, &cancel).await;
    assert_eq!(speech.expect("models"), ["gpt-4o-mini-tts", "tts-1"]);
    let transcription = client
        .list_models(AudioCapability::Transcription, &cancel)
        .await;
    assert_eq!(transcription.expect("models"), ["whisper-1"]);
}

#[test]
fn endpoints_are_validated_before_use() {
    let pool = HttpClientPool::new();
    let key = || Some(SecretKey::new("test-audio-secret"));
    assert!(OpenAiAudioClient::new_with_pool("  ", None, &pool).is_err());
    // A credential must never travel over plain HTTP to another host.
    assert!(OpenAiAudioClient::new_with_pool("http://example.com/v1", key(), &pool).is_err());
    assert!(OpenAiAudioClient::new_with_pool("https://api.openai.com/v1", key(), &pool).is_ok());
}

#[test]
fn local_only_clients_refuse_hosted_endpoints() {
    let pool = HttpClientPool::new();
    let build = |url| OpenAiAudioClient::new_local_only_with_pool(url, None, &pool);
    for local in [
        "http://127.0.0.1:8080/v1",
        "http://localhost:8080/v1",
        "http://192.168.1.20:8080/v1",
        "http://whisper.local/v1",
    ] {
        assert!(build(local).is_ok(), "{local}");
    }
    for hosted in ["https://api.openai.com/v1", "https://localhost.example.com"] {
        assert!(build(hosted).is_err(), "{hosted}");
    }
}

#[test]
fn only_certain_addresses_count_as_staying_on_the_local_network() {
    let pool = HttpClientPool::new();
    for (endpoint, stays_local) in [
        ("http://127.0.0.1:8080/v1", true),
        ("http://localhost:8080/v1", true),
        ("http://192.168.1.20:8080/v1", true),
        // The name may resolve to a public address.
        ("http://whisper.local:8080/v1", false),
        ("https://voice.example.com/v1", false),
    ] {
        let client = OpenAiAudioClient::new_with_pool(endpoint, None, &pool).expect("client");
        assert_eq!(client.stays_on_local_network(), stays_local, "{endpoint}");
    }
    let checked =
        OpenAiAudioClient::new_local_only_with_pool("http://whisper.local:8080/v1", None, &pool)
            .expect("client");
    assert!(checked.stays_on_local_network());
}
