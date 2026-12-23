//! Entry points that expose the private provider stream decoders to the
//! `fuzz/` crate and to property tests.
//!
//! These functions are not part of the supported API. They run the same
//! decoders as [`crate::LlmProvider::stream_chat`], without a network
//! connection or credentials.

use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use shale_core::provider::ProviderKind;
use tokio_util::sync::CancellationToken;

use crate::error::ProviderError;
use crate::http::{Flow, SseDecoder, drive_sse};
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
        ProviderKind::Anthropic => drive(anthropic::sse_decoder_for_fuzzing(), chunks, kind),
        ProviderKind::Google => drive(gemini::sse_decoder_for_fuzzing(), chunks, kind),
        ProviderKind::OpenAi
        | ProviderKind::OpenRouter
        | ProviderKind::OpenAiCompatible
        | ProviderKind::Ollama
        | ProviderKind::LmStudio => drive(openai::sse_decoder_for_fuzzing(kind), chunks, kind),
    };

    // The driver arms an idle timeout for every read, so it needs a timer.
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

fn drive<D: SseDecoder>(decoder: D, chunks: Vec<Vec<u8>>, kind: ProviderKind) -> PartStream {
    let bytes = futures::stream::iter(chunks.into_iter().map(|c| Ok(Bytes::from(c))));
    drive_sse(
        Box::pin(bytes),
        decoder,
        CancellationToken::new(),
        Duration::from_secs(60),
        kind.display_name(),
    )
}
