//! Entry points that expose the private provider stream decoders to the
//! `fuzz/` crate and to property tests.
//!
//! These functions are not part of the supported API. They run the same
//! decoders as [`crate::LlmProvider::stream_chat`], without a network
//! connection or credentials.

use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use reqwest::dns::{Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use serde_json::Value;
use shale_core::provider::ProviderKind;
use shale_net::DnsPolicy;
use tokio_util::sync::CancellationToken;

use crate::error::ProviderError;
use crate::http::{
    Flow, HardenedClient, MAX_TRANSIENT_RETRIES, ResponseBody, SseDecoder, StreamRequest,
    build_provider_clients, drive_body,
};
use crate::sse::SseEvent;
use crate::traits::{PartStream, StreamPart};
use crate::{anthropic, gemini, openai};

/// Decodes `events` with the production decoder for `kind`, including its
/// end-of-stream handling.
///
/// # Errors
/// Returns the first decoder error, exactly as a live stream would report it.
pub fn fuzz_decode_stream(
    kind: ProviderKind,
    events: &[SseEvent],
) -> Result<Vec<StreamPart>, ProviderError> {
    match kind {
        ProviderKind::Anthropic => decode(anthropic::sse_decoder_for_fuzzing(), events),
        ProviderKind::Google => decode(gemini::sse_decoder_for_fuzzing(), events),
        ProviderKind::OpenAi
        | ProviderKind::OpenRouter
        | ProviderKind::OpenAiCompatible
        | ProviderKind::Ollama
        | ProviderKind::LmStudio => decode(openai::sse_decoder_for_fuzzing(kind), events),
    }
}

fn decode<D: SseDecoder>(
    mut decoder: D,
    events: &[SseEvent],
) -> Result<Vec<StreamPart>, ProviderError> {
    let mut parts = VecDeque::new();
    for event in events {
        if decoder.on_event(event.clone(), &mut parts)? == Flow::Done {
            return Ok(parts.into());
        }
    }
    decoder.on_eof(&mut parts)?;
    Ok(parts.into())
}

/// Sends raw response `chunks` through the production stream driver (SSE
/// framing, decoder, and part queue) for `kind`.
///
/// Returns every part the stream yielded, followed by the error that ended it,
/// if any. Callers use different chunk boundaries for the same bytes to check
/// that network batching never changes the result.
///
/// # Panics
/// Panics when called from inside a Tokio runtime, or if a runtime cannot be
/// created.
#[must_use]
pub fn fuzz_drive_stream(
    kind: ProviderKind,
    chunks: Vec<Vec<u8>>,
) -> (Vec<StreamPart>, Option<ProviderError>) {
    let mut stream = match kind {
        ProviderKind::Anthropic => drive(anthropic::sse_decoder_for_fuzzing, chunks, kind),
        ProviderKind::Google => drive(gemini::sse_decoder_for_fuzzing, chunks, kind),
        ProviderKind::OpenAi
        | ProviderKind::OpenRouter
        | ProviderKind::OpenAiCompatible
        | ProviderKind::Ollama
        | ProviderKind::LmStudio => {
            drive(move || openai::sse_decoder_for_fuzzing(kind), chunks, kind)
        }
    };

    // The driver arms an idle timeout for every read, so it needs a timer. The
    // runtime has no I/O driver, so nothing on it can use a socket.
    #[expect(clippy::expect_used, reason = "only tests and fuzz targets call this")]
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("current-thread runtime for stream fuzzing");
    runtime.block_on(async move {
        let mut parts = Vec::new();
        let mut error = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(part) => {
                    assert!(error.is_none(), "stream yielded a part after an error");
                    parts.push(part);
                }
                Err(e) => {
                    assert!(error.is_none(), "stream yielded more than one error");
                    error = Some(e);
                }
            }
        }
        (parts, error)
    })
}

fn drive<D: SseDecoder>(
    new_decoder: impl Fn() -> D + Send + 'static,
    chunks: Vec<Vec<u8>>,
    kind: ProviderKind,
) -> PartStream {
    let bytes = futures::stream::iter(chunks.into_iter().map(|c| Ok(Bytes::from(c))));
    let body = ResponseBody {
        bytes: Box::pin(bytes),
        media_type: Some("text/event-stream".to_owned()),
    };
    // With retries left, the driver would wait and then report the failed
    // resend instead of the error in the stream. `offline_request` keeps this
    // safe even if that changes.
    let request = offline_request(kind, MAX_TRANSIENT_RETRIES);
    drive_body(
        body,
        request,
        new_decoder,
        CancellationToken::new(),
        Duration::from_secs(60),
    )
}

/// The request that the driver would send again after a transient error.
///
/// It cannot open a connection, however many retries are left: its client has no
/// proxy, follows no redirects and refuses to resolve any host name. It carries
/// no key.
fn offline_request(kind: ProviderKind, attempts: u32) -> StreamRequest {
    StreamRequest {
        client: offline_client(),
        // RFC 2606 reserves `.invalid`, so this name exists nowhere either.
        url: "https://fuzzing.invalid/".to_owned(),
        headers: HeaderMap::new(),
        body: Value::Null,
        label: kind.display_name(),
        secret: None,
        attempts,
        retry: crate::http::RetryRule::Transient,
        max_event_bytes: crate::sse::MAX_EVENT_BYTES,
        header_timeout: Duration::from_secs(1),
    }
}

/// Resolver that refuses every host name without asking the system.
struct RefusingResolver;

impl Resolve for RefusingResolver {
    fn resolve(&self, _name: Name) -> Resolving {
        Box::pin(async { Err(OFFLINE_ERROR.into()) })
    }
}

const OFFLINE_ERROR: &str = "stream fuzzing never opens a connection";

fn offline_client() -> HardenedClient {
    // Building a client is slow compared to decoding one fuzz input.
    static CLIENT: OnceLock<HardenedClient> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            #[expect(clippy::expect_used, reason = "only tests and fuzz targets call this")]
            let (client, _) = build_provider_clients(
                true,
                None,
                DnsPolicy::PublicOnly,
                Some(Arc::new(RefusingResolver)),
            )
            .expect("HTTP client without a network for stream fuzzing");
            client
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;
    use crate::http::HttpSendError;

    /// The counter in [`drive`] is only there for speed and stable errors. With
    /// all retries left, sending the request must still fail in the resolver.
    #[tokio::test]
    async fn offline_request_cannot_open_a_connection() {
        let request = offline_request(ProviderKind::OpenAiCompatible, 0);
        let result = request.client.post(&request.url).send().await;
        let Err(HttpSendError::Transport(error)) = result else {
            panic!("the offline client must refuse to connect");
        };
        let mut messages = vec![error.to_string()];
        let mut source = error.source();
        while let Some(cause) = source {
            messages.push(cause.to_string());
            source = cause.source();
        }
        assert!(
            messages.iter().any(|m| m.contains(OFFLINE_ERROR)),
            "{messages:?}"
        );
    }

    /// A transient error before any output is what makes the driver send a
    /// request again. The stream must end with that error at once.
    #[test]
    fn transient_error_ends_the_stream_without_a_retry() {
        let events: [(ProviderKind, &str); 3] = [
            (
                ProviderKind::OpenAi,
                r#"{"error":{"code":429,"message":"slow down"}}"#,
            ),
            (
                ProviderKind::Anthropic,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"slow down"}}"#,
            ),
            (
                ProviderKind::Google,
                r#"{"error":{"code":429,"message":"slow down"}}"#,
            ),
        ];
        for (kind, data) in events {
            let (parts, error) =
                fuzz_drive_stream(kind, vec![format!("data: {data}\n\n").into_bytes()]);
            let error = error.expect("the server error ends the stream");
            assert_eq!(parts, [], "{kind:?}");
            assert!(error.is_transient(), "{kind:?}: {error}");
            assert!(error.to_string().contains("slow down"), "{kind:?}: {error}");
        }
    }
}
