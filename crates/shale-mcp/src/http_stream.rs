//! Resumable `text/event-stream` handling for the Streamable HTTP transport.
//!
//! Two kinds of stream share the `GET` + `Last-Event-ID` + `retry` plumbing:
//!
//! * the response stream of one request, which is resumed when it ends before
//!   the reply arrived. Resuming only ever issues `GET`, so the request itself
//!   (for example a `tools/call` with side effects) is never sent again;
//! * the standalone server stream, on which servers send messages that belong
//!   to no request, such as `notifications/tools/list_changed`.

use std::ops::Deref;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Response, StatusCode, Url};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::error::{FailureKind, McpError, McpResult};
use crate::http::{
    CONNECT_TIMEOUT, HttpTransport, LAST_EVENT_ID_HEADER, PostEra, ReplyBudget, SseParser,
};
use crate::oauth::{AuthRefusal, TokenSet};
use crate::transport::{MAX_MESSAGE_BYTES, TOOLS_LIST_CHANGED_METHOD};

/// Reconnect delay used until the server sends a `retry` field.
const DEFAULT_RETRY: Duration = Duration::from_secs(1);
/// Upper bound on `GET`s issued to recover the reply to one request.
const MAX_RESUMES_PER_REQUEST: u32 = 1_000;
/// Smallest pause before a reconnect, so `retry: 0` cannot cause a busy loop.
const MIN_RECONNECT_PAUSE: Duration = Duration::from_millis(100);
/// Longest pause between resumes of a response the user is waiting for.
const MAX_RESUME_PAUSE: Duration = Duration::from_secs(5);
/// Longest pause between background attempts to reach the server.
const MAX_BACKGROUND_PAUSE: Duration = Duration::from_secs(60);
/// Failed background attempts in a row before Shale stops trying, which takes
/// about five minutes.
pub(crate) const MAX_BACKGROUND_ATTEMPTS: u32 = 12;
/// A server stream that stayed open this long counts as healthy even if it was
/// silent, so an idle timeout in a proxy does not grow the reconnect delay.
const STABLE_SERVER_STREAM: Duration = Duration::from_secs(30);

/// Why a `GET` did not produce an event stream.
#[derive(Debug)]
enum StreamOpenError {
    /// Worth retrying, see [`FailureKind::Temporary`].
    Transient(String),
    /// `404` while using a session id: the session no longer exists, or the
    /// server has no `GET` route at all.
    SessionGone,
    /// `404` without a session id: the server may be down behind a proxy, or it
    /// has no `GET` route.
    NotFound(String),
    /// `401`, which a new OAuth token may solve.
    Unauthorized(AuthRefusal),
    /// The credentials are no longer accepted (`401` or `403`).
    Refused(String),
    /// Another answer that repeating the same `GET` does not change.
    Rejected(String),
    /// The server does not offer this stream (`405` or `501`).
    NotOffered(String),
}

impl StreamOpenError {
    fn into_reason(self) -> String {
        match self {
            Self::Transient(reason)
            | Self::NotFound(reason)
            | Self::Refused(reason)
            | Self::Rejected(reason)
            | Self::NotOffered(reason) => reason,
            Self::Unauthorized(_) => "GET returned HTTP 401".to_owned(),
            Self::SessionGone => "the MCP session expired".to_owned(),
        }
    }
}

/// Reconnect accounting for the reply to one request.
#[derive(Default)]
struct ResumeProgress {
    total: u32,
    /// Resumes since the server last sent a new event id.
    without_new_event: u32,
}

/// Slot for the task reading the standalone server stream.
#[derive(Default)]
pub(crate) struct ServerStreamSlot {
    task: Option<JoinHandle<()>>,
    /// The server advertised messages for this stream.
    wanted: bool,
    /// Not being read until the server answers a request again.
    paused: bool,
}

/// Counts failed background attempts in a row and ends them at a limit.
#[derive(Debug, Default)]
pub(crate) struct BackgroundRetries {
    failures: u32,
}

impl BackgroundRetries {
    /// Records a failure. Returns the pause before the next attempt, or `None`
    /// when there must not be another one.
    pub(crate) fn next_pause(&mut self, retry: Option<Duration>) -> Option<Duration> {
        self.failures = self.failures.saturating_add(1);
        (self.failures < MAX_BACKGROUND_ATTEMPTS)
            .then(|| reconnect_pause(retry, MAX_BACKGROUND_PAUSE, self.failures - 1))
    }

    /// Forgets earlier failures. Returns whether there were any.
    pub(crate) fn reset(&mut self) -> bool {
        std::mem::take(&mut self.failures) > 0
    }
}

/// Exponential backoff starting at `first` and never exceeding `max`.
fn backoff(first: Duration, max: Duration, attempt: u32) -> Duration {
    first.saturating_mul(1 << attempt.min(16)).min(max)
}

/// Pause before reconnect number `attempt` (from 0).
///
/// Doubles up to `ceiling` and is never shorter than the server's `retry`.
/// Up to a quarter of it is random, so that clients cut off by the same outage
/// do not all come back at the same moment.
fn reconnect_pause(retry: Option<Duration>, ceiling: Duration, attempt: u32) -> Duration {
    let floor = retry.unwrap_or(DEFAULT_RETRY).max(MIN_RECONNECT_PAUSE);
    let ceiling = ceiling.max(floor);
    let grown = backoff(floor, ceiling, attempt);
    let shortest = (grown - grown / 4).max(floor);
    let longest = grown.max(floor.saturating_add(floor / 4)).min(ceiling);
    // The first byte of a version 4 UUID is random.
    let random = u32::from(uuid::Uuid::new_v4().as_bytes()[0]);
    shortest + longest.saturating_sub(shortest) / 255 * random
}

/// A `GET` for an event stream that is ready to be sent.
struct StreamRequest {
    request: RequestBuilder,
    had_session: bool,
    /// The OAuth token that `request` carries.
    token: Option<Arc<TokenSet>>,
    /// Limits where a refusal may send Shale for a sign-in.
    is_proxied: bool,
    server_url: Url,
}

/// Opens an event stream for the transport that `owner` returns, and repeats the
/// `GET` once if the server wants a newer OAuth token.
///
/// The transport is not held while waiting for the answer, which some servers
/// hold back until the first event. `None` means that it is gone.
async fn open_stream<T: Deref<Target = HttpTransport>>(
    owner: impl Fn() -> Option<T>,
    last_event_id: Option<HeaderValue>,
) -> Option<Result<Response, StreamOpenError>> {
    let mut renewed = false;
    loop {
        let prepared = owner()?.prepare_stream_request(last_event_id.clone()).await;
        let request = match prepared {
            Ok(request) => request,
            Err(err) => return Some(Err(err)),
        };
        let token = request.token.clone();
        let refusal = match send_stream_request(request).await {
            Err(StreamOpenError::Unauthorized(refusal)) if !renewed => refusal,
            Err(StreamOpenError::Unauthorized(_)) => {
                return Some(Err(StreamOpenError::Refused(
                    "GET returned HTTP 401".into(),
                )));
            }
            outcome => return Some(outcome),
        };
        // A `POST` decides whether a fresh token is bad. Some servers offer no
        // `GET` at all and answer it with `401`.
        match owner()?.renew_token(token, refusal).await {
            Ok(true) => renewed = true,
            Ok(false) => {
                return Some(Err(StreamOpenError::Refused(
                    "GET returned HTTP 401".into(),
                )));
            }
            Err(err) => return Some(Err(StreamOpenError::Transient(err.to_string()))),
        }
    }
}

/// Sends a stream-opening `GET` and classifies the answer.
async fn send_stream_request(request: StreamRequest) -> Result<Response, StreamOpenError> {
    let StreamRequest {
        request,
        had_session,
        is_proxied,
        server_url,
        ..
    } = request;
    let response = request
        .send()
        .await
        .map_err(|err| StreamOpenError::Transient(McpError::from(err).to_string()))?;
    let status = response.status();
    if status == StatusCode::OK {
        let is_event_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().starts_with("text/event-stream"));
        return if is_event_stream {
            Ok(response)
        } else {
            Err(StreamOpenError::Rejected(
                "the server did not answer GET with an event stream".to_owned(),
            ))
        };
    }
    let reason = format!("GET returned HTTP {}", status.as_u16());
    Err(match status {
        StatusCode::NOT_FOUND if had_session => StreamOpenError::SessionGone,
        StatusCode::NOT_FOUND => StreamOpenError::NotFound(reason),
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {
            StreamOpenError::NotOffered(reason)
        }
        StatusCode::UNAUTHORIZED => {
            StreamOpenError::Unauthorized(AuthRefusal::new(&response, &server_url, is_proxied))
        }
        StatusCode::FORBIDDEN => StreamOpenError::Refused(reason),
        _ => match FailureKind::of_status(status.as_u16()) {
            FailureKind::Temporary => StreamOpenError::Transient(reason),
            FailureKind::Final => StreamOpenError::Rejected(reason),
        },
    })
}

impl HttpTransport {
    /// Builds a `GET` for an event stream after re-validating the target.
    ///
    /// Returns an owned request so callers can await the answer, which some
    /// servers hold back until the first event, without borrowing `self`.
    async fn prepare_stream_request(
        &self,
        last_event_id: Option<HeaderValue>,
    ) -> Result<StreamRequest, StreamOpenError> {
        let transient = |err: McpError| StreamOpenError::Transient(err.to_string());
        self.ensure_target_resolved(CONNECT_TIMEOUT)
            .await
            .map_err(transient)?;
        let token = self.bearer().await.map_err(transient)?;
        let had_session = self.session_id().is_some();
        let mut request = self
            .decorate(self.client.get(self.url.clone()), &PostEra::Legacy)
            .header(ACCEPT, "text/event-stream");
        if let Some(id) = last_event_id {
            request = request.header(HeaderName::from_static(LAST_EVENT_ID_HEADER), id);
        }
        Ok(StreamRequest {
            request: self
                .authorize(request, token.as_deref())
                .map_err(transient)?,
            had_session,
            token,
            is_proxied: self.is_proxied(),
            server_url: self.url.clone(),
        })
    }

    /// Reads one connection until the reply to `id` arrives. `None` means the
    /// connection ended or broke first; `parser` then holds the resume point.
    async fn read_until_reply(
        &self,
        response: Response,
        id: u64,
        parser: &mut SseParser,
        budget: &mut ReplyBudget,
    ) -> McpResult<Option<Value>> {
        // The reply may still be produced after an event we refuse to buffer,
        // so an oversized event loses the reply rather than being the reply.
        let oversized = |err: McpError| McpError::ResponseLost(err.to_string());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    tracing::debug!(error = %err.without_url(), "mcp response stream broke");
                    break;
                }
            };
            for event in parser.push(&chunk).map_err(oversized)? {
                if let Some(outcome) = self.handle_payload(&event, Some(id), budget).await {
                    return outcome.map(Some);
                }
            }
        }
        if let Some(event) = parser.finish().map_err(oversized)?
            && let Some(outcome) = self.handle_payload(&event, Some(id), budget).await
        {
            return outcome.map(Some);
        }
        Ok(None)
    }

    /// Reads the reply to request `id`, resuming the stream when it ends early.
    ///
    /// `session` is the session the request was sent in. The caller's timeout
    /// bounds the total time; a dropped stream alone never cancels the request.
    /// `resumable` is whether the request follows the legacy revisions (see
    /// [`HttpTransport::has_legacy_session`]); later ones cannot resume.
    pub(crate) async fn read_sse_response(
        &self,
        mut response: Response,
        id: u64,
        session: Option<String>,
        resumable: bool,
    ) -> McpResult<Value> {
        let mut parser = SseParser::new(MAX_MESSAGE_BYTES);
        let mut budget = ReplyBudget::default();
        let mut progress = ResumeProgress::default();
        loop {
            let previous_event = parser.last_event_id().to_vec();
            if let Some(value) = self
                .read_until_reply(response, id, &mut parser, &mut budget)
                .await?
            {
                return Ok(value);
            }
            if parser.last_event_id() != previous_event {
                progress.without_new_event = 0;
            }
            parser.start_new_connection();
            let resumed = if resumable {
                self.resume_response_stream(&parser, &mut progress, session.as_deref())
                    .await
            } else {
                Err("this protocol version does not support it".to_owned())
            };
            response = resumed.map_err(|reason| {
                McpError::ResponseLost(format!(
                    "event stream ended before the response arrived and could not be \
                     resumed ({reason})"
                ))
            })?;
        }
    }

    /// Waits as long as the server asked for and reopens a response stream.
    ///
    /// Keeps trying through an outage. The caller's timeout ends it, as does a
    /// shutdown or an answer that rules out resuming.
    async fn resume_response_stream(
        &self,
        parser: &SseParser,
        progress: &mut ResumeProgress,
        session: Option<&str>,
    ) -> Result<Response, String> {
        loop {
            let last_event_id = parser
                .last_event_id_header()
                .ok_or_else(|| "the server sent no usable event id".to_owned())?;
            if progress.total >= MAX_RESUMES_PER_REQUEST {
                return Err(format!("gave up after {MAX_RESUMES_PER_REQUEST} resumes"));
            }
            let pause =
                reconnect_pause(parser.retry(), MAX_RESUME_PAUSE, progress.without_new_event);
            progress.total += 1;
            progress.without_new_event += 1;
            let reopen = async {
                tokio::time::sleep(pause).await;
                // Event ids belong to one session. After a re-initialization
                // this one is meaningless, and so is the old request.
                if self.session_id().as_deref() != session {
                    return Err(StreamOpenError::Rejected(
                        "the MCP session was replaced".to_owned(),
                    ));
                }
                open_stream(|| Some(self), Some(last_event_id))
                    .await
                    .unwrap_or(Err(StreamOpenError::SessionGone))
            };
            let opened = tokio::select! {
                biased;
                () = self.wait_until_closed() => {
                    return Err("the server was disconnected".to_owned());
                }
                opened = reopen => opened,
            };
            match opened {
                Ok(response) => return Ok(response),
                Err(StreamOpenError::Transient(reason) | StreamOpenError::NotFound(reason)) => {
                    tracing::debug!(%reason, "retrying mcp response stream resume");
                }
                // An expired session must not surface as `SessionExpired`: the
                // client answers that by sending the request again, and this
                // request has already reached the server.
                Err(err) => return Err(err.into_reason()),
            }
        }
    }

    async fn wait_until_closed(&self) {
        let mut closed = self.closed.subscribe();
        let _ = closed.wait_for(|closed| *closed).await;
    }

    /// Starts reading the standalone server stream, replacing a previous one.
    pub(crate) fn spawn_server_stream(self: &Arc<Self>) {
        if !self.has_legacy_session() {
            self.abort_server_stream();
            return;
        }
        let mut slot = self.server_stream_slot();
        // Checked under the lock, so that a re-initialization that races with
        // a shutdown cannot reopen the stream.
        if *self.closed.borrow() {
            return;
        }
        // The task holds only a weak reference, so dropping the transport
        // without a shutdown still ends the stream.
        let task = tokio::spawn(read_server_stream(Arc::downgrade(self)));
        slot.wanted = true;
        slot.paused = false;
        if let Some(previous) = slot.task.replace(task) {
            previous.abort();
        }
    }

    /// Stops reading the standalone server stream until
    /// [`Self::reopen_paused_server_stream`].
    pub(crate) fn suspend_server_stream(&self) {
        let mut slot = self.server_stream_slot();
        slot.paused = slot.wanted;
        if let Some(task) = slot.task.take() {
            task.abort();
        }
    }

    /// Reads the standalone server stream again if it was suspended, or if its
    /// reader gave up after too many failures.
    pub(crate) fn reopen_paused_server_stream(self: &Arc<Self>) {
        let paused = std::mem::take(&mut self.server_stream_slot().paused);
        if paused {
            self.spawn_server_stream();
        }
    }

    /// Stops reading the standalone server stream. It may be opened again.
    pub(crate) fn abort_server_stream(&self) {
        let slot = std::mem::take(&mut *self.server_stream_slot());
        if let Some(task) = slot.task {
            task.abort();
        }
    }

    /// Closes the standalone server stream for good, stops every attempt to
    /// resume a response, and waits until the stream's connection is released.
    pub(crate) async fn close_server_stream(&self) {
        let task = {
            let mut slot = self.server_stream_slot();
            self.closed.send_replace(true);
            slot.task.take()
        };
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    /// Asks the client to list tools again because a `list_changed` may have
    /// been missed or the server may be gone. If the session is gone, that
    /// request also re-initializes it, which in turn opens a new server stream.
    /// If the server cannot be reached or refuses Shale, the client finds out
    /// and tells the user.
    fn request_tool_resync(&self) {
        self.events
            .send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.abort_server_stream();
    }
}

/// Reads the standalone server stream until the server stops offering it or
/// the transport goes away.
///
/// It only decides about the stream. Whether the server itself still works is
/// for the client to find out, so the first failure in a row and every final
/// answer request a tool refresh. If that fails too, the client suspends this
/// task and takes over the retries. If the refresh starts a new session, the
/// handshake replaces this task.
async fn read_server_stream(transport: Weak<HttpTransport>) {
    let mut parser = SseParser::new(MAX_MESSAGE_BYTES);
    let mut budget = ReplyBudget::renewing();
    let mut first_attempt = true;
    let mut opened_before = false;
    let mut unhealthy_streak = 0u32;
    let mut failed_opens = BackgroundRetries::default();
    let mut resync_requested = false;
    loop {
        let last_event_id = parser.last_event_id_header();
        let resuming = last_event_id.is_some();
        let handshake_incomplete = match transport.upgrade() {
            Some(transport) => transport.handshake_incomplete(),
            None => return,
        };
        let opened = if handshake_incomplete {
            Err(StreamOpenError::SessionGone)
        } else {
            match open_stream(|| transport.upgrade(), last_event_id).await {
                Some(opened) => opened,
                None => return,
            }
        };
        let error = match opened {
            Ok(response) => {
                opened_before = true;
                failed_opens.reset();
                resync_requested = false;
                if !first_attempt && !resuming {
                    // Nothing replays what was sent while disconnected.
                    let Some(transport) = transport.upgrade() else {
                        return;
                    };
                    transport.request_tool_resync();
                }
                first_attempt = false;
                let opened_at = Instant::now();
                let Some(received) =
                    forward_server_messages(&transport, response, &mut parser, &mut budget).await
                else {
                    return;
                };
                parser.start_new_connection();
                unhealthy_streak = if received || opened_at.elapsed() >= STABLE_SERVER_STREAM {
                    0
                } else {
                    unhealthy_streak.saturating_add(1)
                };
                let pause = reconnect_pause(parser.retry(), MAX_BACKGROUND_PAUSE, unhealthy_streak);
                tokio::time::sleep(pause).await;
                continue;
            }
            Err(error) => error,
        };
        first_attempt = false;
        let Some(owner) = transport.upgrade() else {
            return;
        };
        match error {
            // As for `SessionGone` below: if the refresh works, the server has
            // no `GET` route. If not, the client opens the stream again later.
            StreamOpenError::NotFound(reason) if !opened_before => {
                tracing::debug!(%reason, "mcp server stream not found");
                owner.request_tool_resync();
                return;
            }
            StreamOpenError::Transient(reason) | StreamOpenError::NotFound(reason) => {
                tracing::debug!(%reason, "mcp server stream unavailable; will retry");
                if !std::mem::replace(&mut resync_requested, true) {
                    owner.request_tool_resync();
                }
            }
            error @ (StreamOpenError::Refused(_) | StreamOpenError::Unauthorized(_)) => {
                tracing::debug!(reason = %error.into_reason(), "mcp server stream refused");
                owner.request_tool_resync();
                return;
            }
            // The server may only have refused the event id, so try once more
            // with a fresh stream before giving up.
            error if resuming => {
                tracing::debug!(reason = %error.into_reason(), "mcp server stream not resumable");
                parser.forget_event_id();
            }
            // The stream worked before, so a proxy may be answering for a
            // server that is down.
            StreamOpenError::SessionGone if opened_before => {
                if !std::mem::replace(&mut resync_requested, true) {
                    owner.request_tool_resync();
                }
            }
            // Either the session expired, and the refresh starts a new one with
            // a new stream, or the server has no `GET` route.
            StreamOpenError::SessionGone => {
                owner.request_tool_resync();
                return;
            }
            StreamOpenError::Rejected(reason) | StreamOpenError::NotOffered(reason) => {
                tracing::debug!(%reason, "mcp server offers no standalone event stream");
                if opened_before {
                    owner.request_tool_resync();
                }
                return;
            }
        }
        let Some(pause) = failed_opens.next_pause(parser.retry()) else {
            tracing::debug!("giving up on the mcp server stream until the next successful call");
            owner.server_stream_slot().paused = true;
            return;
        };
        drop(owner);
        tokio::time::sleep(pause).await;
    }
}

/// Handles messages from one connection of the server stream. Returns whether
/// any event arrived, or `None` when the transport is gone.
async fn forward_server_messages(
    transport: &Weak<HttpTransport>,
    response: Response,
    parser: &mut SseParser,
    budget: &mut ReplyBudget,
) -> Option<bool> {
    let previous_event = parser.last_event_id().to_vec();
    let mut received = false;
    let mut stream = response.bytes_stream();
    while let Some(Ok(chunk)) = stream.next().await {
        let events = match parser.push(&chunk) {
            Ok(events) => events,
            Err(err) => {
                tracing::warn!(error = %err, "dropping oversized mcp server stream event");
                // Resuming would replay the same event forever.
                parser.forget_event_id();
                return Some(false);
            }
        };
        for event in events {
            received = true;
            let transport = transport.upgrade()?;
            // Replies never belong on this stream, so no request id is given.
            let _ = transport.handle_payload(&event, None, budget).await;
        }
    }
    // An event cut off by the disconnect is dropped; its id was not recorded,
    // so the server replays it when the stream is resumed.
    Some(received || parser.last_event_id() != previous_event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_up_to_the_limit() {
        let first = Duration::from_millis(100);
        let max = Duration::from_secs(5);
        assert_eq!(backoff(first, max, 0), first);
        assert_eq!(backoff(first, max, 3), Duration::from_millis(800));
        assert_eq!(backoff(first, max, 6), max);
        assert_eq!(backoff(first, max, u32::MAX), max);
    }

    #[test]
    fn background_attempts_grow_apart_and_end() {
        let mut retries = BackgroundRetries::default();
        assert!(!retries.reset());
        let pauses: Vec<Duration> = std::iter::from_fn(|| retries.next_pause(None)).collect();
        assert_eq!(pauses.len(), MAX_BACKGROUND_ATTEMPTS as usize - 1);
        assert!(pauses[0] < Duration::from_secs(2));
        let total: Duration = pauses.iter().sum();
        assert!((240..=420).contains(&total.as_secs()), "{total:?}");
        // Only a success allows more attempts.
        assert_eq!(retries.next_pause(None), None);
        assert!(retries.reset());
        assert!(retries.next_pause(None).is_some());
    }

    #[test]
    fn reconnect_pause_grows_varies_and_respects_its_bounds() {
        let ceiling = Duration::from_secs(5);
        let pauses = |retry, attempt| -> Vec<Duration> {
            (0..200)
                .map(|_| reconnect_pause(retry, ceiling, attempt))
                .collect()
        };
        let within = |pauses: &[Duration], low: u64, high: u64| {
            let bounds = Duration::from_millis(low)..=Duration::from_millis(high);
            assert!(pauses.iter().all(|p| bounds.contains(p)), "{pauses:?}");
            assert!(pauses.iter().any(|p| *p != pauses[0]), "not random");
        };
        within(&pauses(None, 0), 1_000, 1_250);
        within(&pauses(None, 2), 3_000, 4_000);
        within(&pauses(None, u32::MAX), 3_750, 5_000);
        within(&pauses(Some(Duration::ZERO), 0), 100, 125);
        // A server may ask for more than the ceiling, but never gets less.
        let long = Duration::from_secs(30);
        assert!(pauses(Some(long), 9).iter().all(|p| *p == long));
    }
}
