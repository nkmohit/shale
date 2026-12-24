//! Turns a streaming response into stream parts.

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use serde_json::Value;
use shale_core::provider::SecretKey;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::{ProviderError, extract_error_message, from_reqwest, redact, truncate_message};
use crate::sse::{SseEvent, SseParser};
use crate::traits::{PartStream, StreamPart};

use super::MAX_UNDECODED_BODY_BYTES;
use super::client::HardenedClient;
use super::request::{ReqCtx, send_request};
use super::retry::{RetryRule, take_retry, wait_before_retry};

/// Boxed stream of raw body bytes with errors already scrubbed.
pub(crate) type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send>>;

/// Converts a response body into a scrubbed [`ByteStream`].
pub(crate) fn byte_stream(
    resp: reqwest::Response,
    label: &'static str,
    secret: Option<SecretKey>,
) -> ByteStream {
    Box::pin(
        resp.bytes_stream()
            .map(move |r| r.map_err(|e| from_reqwest(e, label, secret.as_ref()))),
    )
}

/// How long a stream yields nothing before [`StreamPart::Progress`] is passed on.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// Control flow returned by an [`SseDecoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flow {
    Continue,
    Done,
}

/// Provider-specific translation of SSE events into [`StreamPart`]s.
pub(crate) trait SseDecoder: Send + 'static {
    /// Added to "Check the base URL" when the server did not answer with a
    /// stream. Empty for providers whose API version Shale adds by itself.
    const BASE_URL_HINT: &'static str = "";

    /// Turns a chunk of the body into SSE framing, for servers that stream in another format.
    fn frame(&mut self, chunk: Bytes) -> Bytes {
        chunk
    }

    /// Handles one SSE event. Returning `Flow::Done` ends the stream (the
    /// decoder must have emitted its final parts).
    fn on_event(
        &mut self,
        event: SseEvent,
        out: &mut VecDeque<StreamPart>,
    ) -> Result<Flow, ProviderError>;

    /// Called once at EOF if the decoder never returned `Flow::Done`.
    fn on_eof(&mut self, out: &mut VecDeque<StreamPart>) -> Result<(), ProviderError>;

    /// Whether the model has produced anything: text, reasoning, any part of a
    /// tool call, or billed output tokens. This must include output the decoder
    /// is still buffering or does not display, because a stream that fails
    /// after this point is never sent again.
    fn saw_output(&self) -> bool;

    /// Called once when the stream fails or is cancelled before the decoder
    /// finished, so that content it was still holding back is delivered ahead of
    /// the error.
    fn on_abort(&mut self, _out: &mut VecDeque<StreamPart>) {}
}

/// Whether a body starts like an HTML or XML page. No event stream does. The
/// `Content-Type` is no proof, because small relays label streams `text/html`.
fn starts_with_markup(body: &[u8]) -> bool {
    let body = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
    body.trim_ascii_start().starts_with(b"<")
}

/// A streaming request that can be sent again unchanged.
pub(crate) struct StreamRequest {
    pub client: HardenedClient,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Value,
    pub label: &'static str,
    pub secret: Option<SecretKey>,
    /// Retries already used from [`MAX_TRANSIENT_RETRIES`].
    pub attempts: u32,
    pub retry: RetryRule,
    /// Largest accepted event of the stream.
    pub max_event_bytes: usize,
    /// Response-header deadline, applied afresh to every attempt.
    pub header_timeout: Duration,
}

impl StreamRequest {
    async fn resend(
        &mut self,
        wait: Duration,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, ProviderError> {
        wait_before_retry(wait, cancel).await?;
        let ctx = ReqCtx {
            label: self.label,
            secret: self.secret.as_ref(),
            retry: self.retry,
        };
        send_request(
            || {
                self.client
                    .post(&self.url)
                    .headers(self.headers.clone())
                    .json(&self.body)
            },
            &ctx,
            cancel,
            &mut self.attempts,
            Some(self.header_timeout),
        )
        .await
    }
}

pub(super) struct DriveState<D> {
    pub(super) request: StreamRequest,
    pub(super) new_decoder: Box<dyn Fn() -> D + Send>,
    pub(super) bytes: ByteStream,
    /// Media type of the response, lowercase and without parameters.
    pub(super) media_type: Option<String>,
    /// Body received so far, kept only until the first SSE event arrives.
    pub(super) undecoded: Vec<u8>,
    pub(super) saw_event: bool,
    /// Cleared once a part has been passed on, because a repeat could duplicate it.
    pub(super) replayable: bool,
    /// Set when the server itself reported the failure in its response. Any
    /// other failure after the headers (a lost connection, silence, an early
    /// end) leaves open whether the model ran, so a repeat could be billed twice.
    pub(super) server_reported: bool,
    pub(super) parser: SseParser,
    pub(super) decoder: D,
    pub(super) cancel: CancellationToken,
    pub(super) idle: Duration,
    pub(super) queue: VecDeque<StreamPart>,
    pub(super) pending_err: Option<ProviderError>,
    pub(super) done: bool,
    pub(super) events: Vec<SseEvent>,
    pub(super) last_part_at: Instant,
}

enum Step {
    Cancelled,
    IdleTimeout,
    Chunk(Option<Result<Bytes, ProviderError>>),
}

/// The parts of a response that the stream driver reads.
pub(crate) struct ResponseBody {
    pub bytes: ByteStream,
    /// Media type of the response, lowercase and without parameters.
    pub media_type: Option<String>,
}

impl ResponseBody {
    fn from_response(resp: reqwest::Response, request: &StreamRequest) -> Self {
        let media_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        Self {
            bytes: byte_stream(resp, request.label, request.secret.clone()),
            media_type,
        }
    }
}

impl<D: SseDecoder> DriveState<D> {
    pub(super) fn new(
        body: ResponseBody,
        request: StreamRequest,
        new_decoder: Box<dyn Fn() -> D + Send>,
        cancel: CancellationToken,
        idle: Duration,
    ) -> Self {
        let parser = SseParser::with_max_event_bytes(request.max_event_bytes);
        Self {
            bytes: body.bytes,
            media_type: body.media_type,
            decoder: new_decoder(),
            done: false,
            pending_err: None,
            request,
            new_decoder,
            undecoded: Vec::new(),
            saw_event: false,
            replayable: true,
            server_reported: false,
            parser,
            cancel,
            idle,
            queue: VecDeque::new(),
            events: Vec::new(),
            last_part_at: Instant::now(),
        }
    }

    /// Takes a retry for `err` if sending the request again is safe: the server
    /// reported a transient error itself, and nothing the model produced has
    /// arrived yet.
    fn take_replay(&mut self, err: &ProviderError) -> Option<Duration> {
        // A stream that has started may already be billed in full.
        if self.request.retry != RetryRule::Transient
            || !self.server_reported
            || !self.replayable
            || self.decoder.saw_output()
            || !err.is_transient()
        {
            return None;
        }
        let provider_delay = err.retry_after_secs().map(Duration::from_secs);
        take_retry(&mut self.request.attempts, provider_delay)
    }

    /// Tells the user why a response that broke off without any output was not
    /// requested again.
    fn explain_no_replay(&self, err: ProviderError) -> ProviderError {
        if !self.replayable || self.decoder.saw_output() {
            return err;
        }
        let explain = |msg: String| {
            format!(
                "{msg}. No reply had arrived yet. Shale did not send the request again, because \
                 the provider may already have billed it"
            )
        };
        match err {
            ProviderError::Network(msg) => ProviderError::Network(explain(msg)),
            ProviderError::Truncated(msg) => ProviderError::Truncated(explain(msg)),
            other => other,
        }
    }

    fn html_page_error(&self) -> ProviderError {
        ProviderError::InvalidConfig(format!(
            "{}: base URL returned an HTML page, not an API stream. Check the base URL{}",
            self.request.label,
            D::BASE_URL_HINT
        ))
    }

    /// Explains a `200` body that ended without a single SSE event, or returns
    /// `None` if it looks like an event stream that was cut off.
    fn non_stream_error(&mut self) -> Option<ProviderError> {
        let label = self.request.label;
        let body = String::from_utf8_lossy(&self.undecoded).into_owned();
        let text = body.trim();
        match serde_json::from_str::<Value>(text) {
            Ok(value @ (Value::Object(_) | Value::Array(_))) => {
                Some(self.json_body_error(text, &value))
            }
            _ => self
                .media_type
                .as_deref()
                .filter(|media_type| *media_type != "text/event-stream")
                .map(|media_type| {
                    ProviderError::InvalidConfig(format!(
                        "{label}: base URL returned {}, not an API stream. Check the base URL{}",
                        truncate_message(&redact(media_type, self.request.secret.as_ref())),
                        D::BASE_URL_HINT
                    ))
                }),
        }
    }

    fn json_body_error(&mut self, text: &str, value: &Value) -> ProviderError {
        let label = self.request.label;
        // Gemini wraps error bodies in a one-element array.
        let object = value.get(0).unwrap_or(value);
        if object.get("error").is_some_and(|e| !e.is_null()) {
            // The decoder already knows how this provider encodes auth, rate
            // limit and overload errors, so let it classify the body. It reports
            // shapes it does not know as protocol errors, which are less
            // specific than the message extracted below.
            let event = SseEvent {
                event: None,
                data: object.to_string(),
                id: None,
            };
            if let Err(err) = self.decoder.on_event(event, &mut VecDeque::new())
                && !matches!(err, ProviderError::Protocol(_))
            {
                self.server_reported = true;
                return err;
            }
        } else if ["choices", "content", "candidates"]
            .iter()
            .any(|key| object.get(key).is_some())
        {
            return ProviderError::InvalidConfig(format!(
                "{label}: server ignored streaming and returned a complete JSON response. Shale \
                 needs an endpoint that supports streaming"
            ));
        }
        match extract_error_message(text) {
            Some(msg) => ProviderError::Protocol(format!(
                "{label}: {}",
                truncate_message(&redact(&msg, self.request.secret.as_ref()))
            )),
            None => ProviderError::InvalidConfig(format!(
                "{label}: base URL returned JSON, not an API stream. Check the base URL{}",
                D::BASE_URL_HINT
            )),
        }
    }

    /// Takes the next part to yield, leaving out [`StreamPart::Progress`] unless nothing else
    /// was yielded for [`PROGRESS_INTERVAL`].
    pub(super) fn next_part(&mut self, now: Instant) -> Option<StreamPart> {
        while let Some(part) = self.queue.pop_front() {
            let is_news = !matches!(part, StreamPart::Progress)
                || now.saturating_duration_since(self.last_part_at) >= PROGRESS_INTERVAL;
            if is_news {
                self.last_part_at = now;
                return Some(part);
            }
        }
        None
    }

    /// Ends the stream with `err` after releasing content held by the decoder.
    pub(super) fn abort(&mut self, err: ProviderError) {
        self.decoder.on_abort(&mut self.queue);
        self.pending_err = Some(err);
        self.done = true;
    }

    fn handle_events(&mut self) {
        let events = std::mem::take(&mut self.events);
        for ev in events {
            match self.decoder.on_event(ev, &mut self.queue) {
                Ok(Flow::Continue) => {}
                Ok(Flow::Done) => {
                    self.done = true;
                    return;
                }
                Err(e) => {
                    self.server_reported = true;
                    self.abort(e);
                    return;
                }
            }
        }
    }

    fn handle_eof(&mut self) {
        match self.parser.finish() {
            Ok(Some(ev)) => {
                self.saw_event = true;
                self.events.push(ev);
                self.handle_events();
                if self.done {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                self.abort(e);
                return;
            }
        }
        if !self.saw_event
            && let Some(err) = self.non_stream_error()
        {
            self.pending_err = Some(err);
            self.done = true;
            return;
        }
        if let Err(e) = self.decoder.on_eof(&mut self.queue) {
            self.pending_err = Some(self.explain_no_replay(e));
        }
        self.done = true;
    }
}

/// Drives an SSE response through a decoder, yielding [`StreamPart`]s.
///
/// Ends after the decoder signals completion, at EOF, on the first error, on
/// cancellation (yielding [`ProviderError::Cancelled`]), or after `idle`
/// without bytes. Dropping the returned stream closes the connection.
///
/// A transient error that the server reports before any model output is not
/// yielded: `request` is sent again with a fresh decoder, within its retry
/// budget. A lost connection, silence or an early end is always yielded, because
/// the model may have run and been billed without anything reaching Shale.
pub(crate) fn drive_sse<D: SseDecoder>(
    resp: reqwest::Response,
    request: StreamRequest,
    new_decoder: impl Fn() -> D + Send + 'static,
    cancel: CancellationToken,
    idle: Duration,
) -> PartStream {
    let body = ResponseBody::from_response(resp, &request);
    drive_body(body, request, new_decoder, cancel, idle)
}

/// Like [`drive_sse`], for a response whose body is already a byte stream.
pub(crate) fn drive_body<D: SseDecoder>(
    body: ResponseBody,
    request: StreamRequest,
    new_decoder: impl Fn() -> D + Send + 'static,
    cancel: CancellationToken,
    idle: Duration,
) -> PartStream {
    let state = DriveState::new(body, request, Box::new(new_decoder), cancel, idle);
    Box::pin(futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(part) = st.next_part(Instant::now()) {
                if st.replayable {
                    st.replayable = false;
                    // It can hold megabytes of attachments and is not needed again.
                    st.request.body = Value::Null;
                }
                return Some((Ok(part), st));
            }
            if let Some(err) = st.pending_err.take() {
                st.done = true;
                let Some(wait) = st.take_replay(&err) else {
                    return Some((Err(err), st));
                };
                tracing::debug!(
                    provider = st.request.label,
                    error = %err,
                    attempt = st.request.attempts,
                    wait_ms = wait.as_millis(),
                    "retrying stream after the server reported an error before any output"
                );
                // Close the failed response before waiting.
                st.bytes = Box::pin(futures::stream::empty());
                match st.request.resend(wait, &st.cancel).await {
                    Ok(resp) => {
                        let body = ResponseBody::from_response(resp, &st.request);
                        st = DriveState::new(body, st.request, st.new_decoder, st.cancel, st.idle);
                        continue;
                    }
                    Err(err) => return Some((Err(err), st)),
                }
            }
            if st.done {
                return None;
            }
            let cancel = st.cancel.clone();
            let step = tokio::select! {
                biased;
                () = cancel.cancelled() => Step::Cancelled,
                r = tokio::time::timeout(st.idle, st.bytes.next()) => match r {
                    Ok(chunk) => Step::Chunk(chunk),
                    Err(_) => Step::IdleTimeout,
                },
            };
            match step {
                Step::Cancelled => st.abort(ProviderError::Cancelled),
                Step::IdleTimeout => {
                    let err = ProviderError::Network(format!(
                        "{}: no data received for {}s",
                        st.request.label,
                        st.idle.as_secs()
                    ));
                    let err = st.explain_no_replay(err);
                    st.abort(err);
                }
                Step::Chunk(Some(Ok(bytes))) => {
                    if !st.saw_event {
                        let room = MAX_UNDECODED_BODY_BYTES.saturating_sub(st.undecoded.len());
                        st.undecoded
                            .extend_from_slice(&bytes[..bytes.len().min(room)]);
                        if starts_with_markup(&st.undecoded) {
                            st.pending_err = Some(st.html_page_error());
                            st.done = true;
                            continue;
                        }
                    }
                    // After the check above, which has to see the body as the server sent it.
                    let bytes = st.decoder.frame(bytes);
                    let mut events = std::mem::take(&mut st.events);
                    match st.parser.push_into(&bytes, &mut events) {
                        Ok(()) => {
                            if !st.saw_event && !events.is_empty() {
                                st.saw_event = true;
                                st.undecoded = Vec::new();
                            }
                            st.events = events;
                            st.handle_events();
                        }
                        Err(e) => st.abort(e),
                    }
                }
                Step::Chunk(Some(Err(e))) => {
                    let err = st.explain_no_replay(e);
                    st.abort(err);
                }
                Step::Chunk(None) => st.handle_eof(),
            }
        }
    }))
}
