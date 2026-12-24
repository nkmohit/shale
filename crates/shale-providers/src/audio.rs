//! OpenAI-compatible speech-to-text and text-to-speech HTTP client.
//!
//! Speaks `/audio/transcriptions`, `/audio/speech` and `/models` of OpenAI, Groq
//! and local servers such as whisper.cpp. Uses the same hardened URL validation,
//! connect-time DNS pinning, redirect blocking and bounded body reads as the chat
//! providers.

use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use shale_core::provider::{ProviderKind, SecretKey};
use shale_core::voice::{AudioCapability, audio_api_base_url};
use tokio_util::sync::CancellationToken;

use crate::catalog::audio_model_capability;
use crate::error::ProviderError;
use crate::http::{
    HardenedClient, HttpClientPool, MAX_JSON_BODY_BYTES, MAX_TRANSIENT_RETRIES, METADATA_TIMEOUT,
    ReqCtx, RetryRule, is_local_address, is_local_network_url, join_url, read_body_strict,
    send_request, sensitive_header, validate_base_url,
};
use crate::updater::sha256_hex;

/// Upload limit of the OpenAI transcription API.
pub const MAX_TRANSCRIPTION_UPLOAD_BYTES: usize = 25 * 1024 * 1024;

/// Largest synthesized audio file accepted. A 3,500 character passage is roughly
/// 12 MiB of 24 kHz mono WAV.
const MAX_SPEECH_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Total time for one audio request. Local models on slow hardware can need
/// minutes; the user can cancel at any point.
const AUDIO_TIMEOUT: Duration = Duration::from_secs(300);

/// Hardened client for one OpenAI-compatible audio endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiAudioClient {
    client: HardenedClient,
    base_url: String,
    api_key: Option<SecretKey>,
    stays_on_local_network: bool,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
}

#[derive(Serialize)]
struct SpeechRequest<'a> {
    model: &'a str,
    voice: &'a str,
    input: &'a str,
    response_format: &'static str,
}

#[derive(Deserialize)]
struct ModelList {
    data: Vec<ModelEntry>,
}

#[derive(Deserialize)]
struct ModelEntry {
    id: String,
}

impl OpenAiAudioClient {
    /// Creates a client for `endpoint_url`, which may be an API base URL or a
    /// full `/audio/...` URL, reusing HTTP clients from `pool`.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] if the URL is empty, malformed or
    /// violates transport security rules.
    pub fn new_with_pool(
        endpoint_url: &str,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        Self::build(endpoint_url, api_key, pool, false)
    }

    /// Like [`Self::new_with_pool`], but accepts only endpoints on this computer
    /// or the local network, and connects only to such addresses. A local name
    /// that resolves to a public address is refused too.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] for hosted endpoints as well.
    pub fn new_local_only_with_pool(
        endpoint_url: &str,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
    ) -> Result<Self, ProviderError> {
        Self::build(endpoint_url, api_key, pool, true)
    }

    fn build(
        endpoint_url: &str,
        api_key: Option<SecretKey>,
        pool: &HttpClientPool,
        local_network_only: bool,
    ) -> Result<Self, ProviderError> {
        let endpoint = audio_api_base_url(endpoint_url);
        if endpoint.is_empty() {
            return Err(ProviderError::InvalidConfig(
                "Audio: endpoint URL is required".into(),
            ));
        }
        // Without a key a local server on the LAN may use plain HTTP; with one,
        // every host except loopback must use HTTPS.
        let kind = if api_key.is_some() {
            ProviderKind::OpenAiCompatible
        } else {
            ProviderKind::Ollama
        };
        let base = validate_base_url(kind, endpoint, api_key.is_some())?;
        if local_network_only && !is_local_network_url(&base.url) {
            return Err(ProviderError::InvalidConfig(
                "Audio: the endpoint is not on this computer or the local network".into(),
            ));
        }
        let dns_kind = if local_network_only {
            ProviderKind::Ollama
        } else {
            kind
        };
        let (_, client) = pool.get_or_build(base.bypass_proxy(), base.dns_policy(dns_kind))?;
        // Only the local-only client checks what a name resolves to, so with the
        // other one a name counts only when it always means this computer.
        let stays_on_local_network = local_network_only || is_local_address(&base.url);
        Ok(Self {
            stays_on_local_network,
            client,
            base_url: base.url,
            api_key,
        })
    }

    /// Whether requests can only go to this computer or the local network.
    #[must_use]
    pub fn stays_on_local_network(&self) -> bool {
        self.stays_on_local_network
    }

    /// Transcribes a WAV recording. `language` is an optional ISO 639-1 hint.
    ///
    /// # Errors
    /// Returns [`ProviderError`] when the recording is too large, the request
    /// fails or is cancelled, or the response is malformed.
    pub async fn transcribe(
        &self,
        wav: &[u8],
        model: &str,
        language: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<String, ProviderError> {
        const LABEL: &str = "Transcription";
        if wav.len() > MAX_TRANSCRIPTION_UPLOAD_BYTES {
            return Err(ProviderError::InvalidConfig(format!(
                "{LABEL}: the recording is larger than 25 MB"
            )));
        }
        let mut fields = vec![("model", model), ("response_format", "json")];
        if let Some(language) = language.filter(|value| !value.is_empty()) {
            fields.push(("language", language));
        }
        let (content_type, body) = encode_transcription_form(wav, &fields);
        let content_type = HeaderValue::from_str(&content_type)
            .map_err(|_| ProviderError::InvalidConfig(format!("{LABEL}: invalid form boundary")))?;
        let url = join_url(&self.base_url, "/audio/transcriptions");
        let response = self
            .post(LABEL, &url, content_type, body, MAX_JSON_BODY_BYTES, cancel)
            .await?;
        let parsed: TranscriptionResponse = parse_json(LABEL, &response)?;
        Ok(parsed.text.trim().to_owned())
    }

    /// Synthesizes `input` and returns the WAV file sent by the server.
    ///
    /// # Errors
    /// Returns [`ProviderError`] when the request fails or is cancelled, or the
    /// response is empty or too large.
    pub async fn synthesize(
        &self,
        input: &str,
        model: &str,
        voice: &str,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ProviderError> {
        const LABEL: &str = "Speech";
        let body = serde_json::to_vec(&SpeechRequest {
            model,
            voice,
            input,
            response_format: "wav",
        })
        .map_err(|err| ProviderError::Protocol(format!("{LABEL}: {err}")))?;
        let url = join_url(&self.base_url, "/audio/speech");
        let audio = self
            .post(
                LABEL,
                &url,
                HeaderValue::from_static("application/json"),
                body.into(),
                MAX_SPEECH_BODY_BYTES,
                cancel,
            )
            .await?;
        if audio.is_empty() {
            return Err(ProviderError::Protocol(format!(
                "{LABEL}: the server returned no audio"
            )));
        }
        Ok(audio)
    }

    /// Lists the endpoint's models that provide `capability`, sorted by id.
    ///
    /// # Errors
    /// Returns [`ProviderError`] when the request fails or the response is not a
    /// model list.
    pub async fn list_models(
        &self,
        capability: AudioCapability,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, ProviderError> {
        const LABEL: &str = "Audio models";
        let headers = self.auth_headers(LABEL)?;
        let url = join_url(&self.base_url, "/models");
        let ctx = ReqCtx {
            label: LABEL,
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        let response = send_request(
            || {
                self.client
                    .get(&url)
                    .headers(headers.clone())
                    .timeout(METADATA_TIMEOUT)
            },
            &ctx,
            cancel,
            &mut 0,
            // The request timeout above already covers waiting for headers.
            None,
        )
        .await?;
        let body = read_unless_cancelled(response, MAX_JSON_BODY_BYTES, &ctx, cancel).await?;
        let list: ModelList = parse_json(LABEL, &body)?;
        let mut models: Vec<String> = list
            .data
            .into_iter()
            .map(|entry| entry.id)
            .filter(|id| audio_model_capability(id) == Some(capability))
            .collect();
        models.sort();
        models.dedup();
        Ok(models)
    }

    async fn post(
        &self,
        label: &'static str,
        url: &str,
        content_type: HeaderValue,
        body: Bytes,
        response_limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ProviderError> {
        let mut headers = self.auth_headers(label)?;
        headers.insert(CONTENT_TYPE, content_type);
        let ctx = ReqCtx {
            label,
            secret: self.api_key.as_ref(),
            retry: RetryRule::Transient,
        };
        // No repeat after a lost connection: the server may have done the paid work.
        let mut attempts = MAX_TRANSIENT_RETRIES;
        let response = send_request(
            || {
                self.client
                    .post(url)
                    .headers(headers.clone())
                    // Cloning `Bytes` shares the buffer between retries.
                    .body(body.clone())
                    .timeout(AUDIO_TIMEOUT)
            },
            &ctx,
            cancel,
            &mut attempts,
            // The request timeout above already covers waiting for headers.
            None,
        )
        .await?;
        read_unless_cancelled(response, response_limit, &ctx, cancel).await
    }

    fn auth_headers(&self, label: &str) -> Result<HeaderMap, ProviderError> {
        let mut headers = HeaderMap::new();
        if let Some(key) = &self.api_key {
            headers.insert(AUTHORIZATION, sensitive_header("Bearer ", key, label)?);
        }
        Ok(headers)
    }
}

async fn read_unless_cancelled(
    response: reqwest::Response,
    limit: usize,
    ctx: &ReqCtx<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, ProviderError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        body = read_body_strict(response, limit, ctx) => body,
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(
    label: &str,
    body: &[u8],
) -> Result<T, ProviderError> {
    // The body is not quoted: it can hold what the user said.
    serde_json::from_slice(body).map_err(|_| {
        ProviderError::Protocol(format!("{label}: unexpected response from the server"))
    })
}

/// Encodes the `multipart/form-data` upload, returning its content type and body.
///
/// The boundary is derived from the audio's own hash, so it cannot be contained
/// in the recording. Field values come from single-line settings that had control
/// characters removed, so they cannot end their part early either.
fn encode_transcription_form(wav: &[u8], fields: &[(&str, &str)]) -> (String, Bytes) {
    let boundary = format!("shale-{}", &sha256_hex(wav)[..40]);
    let mut body = Vec::with_capacity(wav.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (
        format!("multipart/form-data; boundary={boundary}"),
        body.into(),
    )
}
