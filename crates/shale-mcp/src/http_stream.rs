//! Resumable `text/event-stream` handling for the Streamable HTTP transport.
//!
//! Two kinds of stream share the `GET` + `Last-Event-ID` + `retry` plumbing:
//!
//! * the response stream of one request, which is resumed when it ends before
//!   the reply arrived. Resuming only ever issues `GET`, so the request itself
//!   (for example a `tools/call` with side effects) is never sent again;
//! * the standalone server stream, on which servers send messages that belong
//!   to no request, such as `notifications/tools/list_changed`.

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::error::{McpError, McpResult};
use crate::http::{CONNECT_TIMEOUT, HttpTransport, LAST_EVENT_ID_HEADER, ReplyBudget, SseParser};
use crate::transport::{MAX_MESSAGE_BYTES, TOOLS_LIST_CHANGED_METHOD};

/// Reconnect delay used until the server sends a `retry` field.
const DEFAULT_RETRY: Duration = Duration::from_secs(1);
/// Upper bound on `GET`s issued to recover the reply to one request.
const MAX_RESUMES_PER_REQUEST: u32 = 1_000;
/// Consecutive failed `GET`s after which a request's reply is given up.
const MAX_CONSECUTIVE_RESUME_FAILURES: u32 = 5;
/// Smallest pause before a resume, so `retry: 0` cannot cause a busy loop.
const MIN_RESUME_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RESUME_BACKOFF: Duration = Duration::from_secs(5);
const MAX_SERVER_STREAM_BACKOFF: Duration = Duration::from_secs(60);
/// A server stream that stayed open this long counts as healthy even if it was
/// silent, so an idle timeout in a proxy does not grow the reconnect delay.
const STABLE_SERVER_STREAM: Duration = Duration::from_secs(30);

/// Why a `GET` did not produce an event stream.
#[derive(Debug)]
enum StreamOpenError {
    /// Worth retrying: network failure, overload, or a conflict with a
    /// previous connection the server has not noticed is gone.
    Transient(String),
    /// `404` while using a session id: the session no longer exists.
    SessionGone,
    /// The server does not offer this stream (for example `405`).
    Rejected(String),
}

impl StreamOpenError {
    fn into_reason(self) -> String {
        match self {
            Self::Transient(reason) | Self::Rejected(reason) => reason,
            Self::SessionGone => "the MCP session expired".to_owned(),
        }
    }
}

/// Reconnect accounting for the reply to one request.
#[derive(Default)]
struct ResumeProgress {
    total: u32,
    consecutive_failures: u32,
    /// Resumes since the server last sent a new event id.
    without_new_event: u32,
}

/// Slot for the task reading the standalone server stream.
#[derive(Default)]
pub(crate) struct ServerStreamSlot {
    task: Option<JoinHandle<()>>,
    /// Set on shutdown so a concurrent re-initialization cannot reopen it.
    closed: bool,
}

/// Exponential backoff starting at `first` and never exceeding `max`.
fn backoff(first: Duration, max: Duration, attempt: u32) -> Duration {
    first.saturating_mul(1 << attempt.min(16)).min(max)
}

/// Sends a stream-opening `GET` and classifies the answer.
async fn send_stream_request(
    request: RequestBuilder,
    had_session: bool,
) -> Result<Response, StreamOpenError> {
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
        StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS => {
            StreamOpenError::Transient(reason)
        }
        StatusCode::NOT_IMPLEMENTED => StreamOpenError::Rejected(reason),
        _ if status.is_server_error() => StreamOpenError::Transient(reason),
        _ => StreamOpenError::Rejected(reason),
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
    ) -> Result<(RequestBuilder, bool), StreamOpenError> {
        self.ensure_target_resolved(CONNECT_TIMEOUT)
            .await
            .map_err(|err| StreamOpenError::Transient(err.to_string()))?;
        let had_session = self.session_id().is_some();
        let mut request = self
            .decorate(self.client.get(self.url.clone()), true)
            .header(ACCEPT, "text/event-stream");
        if let Some(id) = last_event_id {
            request = request.header(HeaderName::from_static(LAST_EVENT_ID_HEADER), id);
        }
        Ok((request, had_session))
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
    pub(crate) async fn read_sse_response(
        &self,
        mut response: Response,
        id: u64,
        session: Option<String>,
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
            response = self
                .resume_response_stream(&parser, &mut progress, session.as_deref())
                .await
                .map_err(|reason| {
                    McpError::ResponseLost(format!(
                        "event stream ended before the response arrived and could not be \
                         resumed ({reason}); the request may still have taken effect on the server"
                    ))
                })?;
        }
    }

    /// Waits as long as the server asked for and reopens a response stream.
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
            let pause = backoff(
                MIN_RESUME_BACKOFF,
                MAX_RESUME_BACKOFF,
                progress.without_new_event,
            );
            tokio::time::sleep(parser.retry().unwrap_or(DEFAULT_RETRY).max(pause)).await;
            // Event ids belong to one session. After a re-initialization or a
            // shutdown this one is meaningless, and so is the old request.
            if self.server_stream_closed() || self.session_id().as_deref() != session {
                return Err("the MCP session was closed or replaced".to_owned());
            }
            progress.total += 1;
            progress.without_new_event += 1;
            let opened = match self.prepare_stream_request(Some(last_event_id)).await {
                Ok((request, had_session)) => send_stream_request(request, had_session).await,
                Err(err) => Err(err),
            };
            match opened {
                Ok(response) => {
                    progress.consecutive_failures = 0;
                    return Ok(response);
                }
                Err(StreamOpenError::Transient(reason)) => {
                    progress.consecutive_failures += 1;
                    if progress.consecutive_failures >= MAX_CONSECUTIVE_RESUME_FAILURES {
                        return Err(reason);
                    }
                    tracing::debug!(%reason, "retrying mcp response stream resume");
                }
                // An expired session must not surface as `SessionExpired`: the
                // client answers that by sending the request again, and this
                // request has already reached the server.
                Err(err) => return Err(err.into_reason()),
            }
        }
    }

    fn server_stream_closed(&self) -> bool {
        self.server_stream_slot().closed
    }

    /// Starts reading the standalone server stream, replacing a previous one.
    pub(crate) fn spawn_server_stream(self: &Arc<Self>) {
        let mut slot = self.server_stream_slot();
        if slot.closed {
            return;
        }
        // The task holds only a weak reference, so dropping the transport
        // without a shutdown still ends the stream.
        let task = tokio::spawn(read_server_stream(Arc::downgrade(self)));
        if let Some(previous) = slot.task.replace(task) {
            previous.abort();
        }
    }

    /// Closes the standalone server stream for good and waits until its
    /// connection is released.
    pub(crate) async fn close_server_stream(&self) {
        let task = {
            let mut slot = self.server_stream_slot();
            slot.closed = true;
            slot.task.take()
        };
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    /// Asks the client to list tools again because a `list_changed` may have
    /// been missed. If the session is gone, that request also re-initializes
    /// it, which in turn opens a new server stream.
    fn request_tool_resync(&self) {
        self.events
            .send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        if let Some(task) = self.server_stream_slot().task.take() {
            task.abort();
        }
    }
}

/// Reads the standalone server stream until the server stops offering it, the
/// session ends, or the transport goes away.
async fn read_server_stream(transport: Weak<HttpTransport>) {
    let mut parser = SseParser::new(MAX_MESSAGE_BYTES);
    let mut budget = ReplyBudget::renewing();
    let mut first_attempt = true;
    let mut unhealthy_streak = 0u32;
    loop {
        let last_event_id = parser.last_event_id_header();
        let resuming = last_event_id.is_some();
        let prepared = {
            let Some(transport) = transport.upgrade() else {
                return;
            };
            transport.prepare_stream_request(last_event_id).await
        };
        let opened = match prepared {
            Ok((request, had_session)) => send_stream_request(request, had_session).await,
            Err(err) => Err(err),
        };
        let mut healthy = false;
        match opened {
            Ok(response) => {
                if !first_attempt && !resuming {
                    // Nothing replays what was sent while disconnected.
                    let Some(transport) = transport.upgrade() else {
                        return;
                    };
                    transport.request_tool_resync();
                }
                let opened_at = Instant::now();
                let Some(received) =
                    forward_server_messages(&transport, response, &mut parser, &mut budget).await
                else {
                    return;
                };
                healthy = received || opened_at.elapsed() >= STABLE_SERVER_STREAM;
            }
            Err(StreamOpenError::Transient(reason)) => {
                tracing::debug!(%reason, "mcp server stream unavailable; will retry");
            }
            // The server may only have refused the event id, so try once more
            // with a fresh stream before giving up.
            Err(err) if resuming => {
                tracing::debug!(reason = %err.into_reason(), "mcp server stream not resumable");
                parser.forget_event_id();
            }
            Err(StreamOpenError::SessionGone) => {
                if let Some(transport) = transport.upgrade() {
                    transport.request_tool_resync();
                }
                return;
            }
            Err(StreamOpenError::Rejected(reason)) => {
                tracing::debug!(%reason, "mcp server offers no standalone event stream");
                return;
            }
        }
        first_attempt = false;
        parser.start_new_connection();
        unhealthy_streak = if healthy { 0 } else { unhealthy_streak + 1 };
        let pause = backoff(DEFAULT_RETRY, MAX_SERVER_STREAM_BACKOFF, unhealthy_streak);
        let pause = match parser.retry() {
            // A healthy stream reconnects as soon as the server allows it.
            Some(retry) if healthy => retry.max(MIN_RESUME_BACKOFF),
            Some(retry) => retry.max(pause),
            None => pause,
        };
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
}
