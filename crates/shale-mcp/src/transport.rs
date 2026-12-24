//! Transport abstraction shared by the stdio and Streamable HTTP implementations.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::{mpsc, watch};

use crate::error::McpResult;
use crate::jsonrpc::RequestId;
use crate::mirror::ToolHeaderBindings;

/// Maximum size of one JSON-RPC line/event/body accepted from a server.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// Default capacity of the bounded transport notification queue per connection.
pub const TRANSPORT_EVENT_QUEUE_CAP: usize = 64;
/// Maximum byte length accepted for a server notification `method` name.
pub const MAX_NOTIFICATION_METHOD_BYTES: usize = 256;
/// Maximum serialized byte size retained for a single server notification's
/// `params` payload. Larger payloads are stripped before queueing.
pub const MAX_NOTIFICATION_PARAMS_BYTES: usize = 16 * 1024;

/// Maximum serialized size of a server request's `params` handed to the client.
/// Larger payloads are stripped, so the request is answered as invalid.
pub const MAX_SERVER_REQUEST_PARAMS_BYTES: usize = 64 * 1024;
/// Server requests that can wait for the client's event loop.
const SERVER_REQUEST_QUEUE_CAP: usize = 16;

pub(crate) const ELICITATION_CREATE_METHOD: &str = "elicitation/create";
pub(crate) const TOOLS_LIST_CHANGED_METHOD: &str = "notifications/tools/list_changed";
pub(crate) const PROMPTS_LIST_CHANGED_METHOD: &str = "notifications/prompts/list_changed";
pub(crate) const RESOURCES_LIST_CHANGED_METHOD: &str = "notifications/resources/list_changed";

/// Number of `list_changed` notifications seen for each list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ListChangedCounts {
    tools: u64,
    prompts: u64,
    resources: u64,
}

impl ListChangedCounts {
    fn slot_mut(&mut self, method: &str) -> Option<&mut u64> {
        match method {
            TOOLS_LIST_CHANGED_METHOD => Some(&mut self.tools),
            PROMPTS_LIST_CHANGED_METHOD => Some(&mut self.prompts),
            RESOURCES_LIST_CHANGED_METHOD => Some(&mut self.resources),
            _ => None,
        }
    }

    /// Marks one list that differs from `current` as seen, returning its method.
    fn take_next_change(&mut self, current: Self) -> Option<&'static str> {
        for (seen, now, method) in [
            (&mut self.tools, current.tools, TOOLS_LIST_CHANGED_METHOD),
            (
                &mut self.prompts,
                current.prompts,
                PROMPTS_LIST_CHANGED_METHOD,
            ),
            (
                &mut self.resources,
                current.resources,
                RESOURCES_LIST_CHANGED_METHOD,
            ),
        ] {
            if *seen != now {
                *seen = now;
                return Some(method);
            }
        }
        None
    }
}

/// Asynchronous events surfaced by a transport outside of request/response.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportEvent {
    /// A server notification (`notifications/...`).
    Notification {
        method: String,
        params: Option<Value>,
    },
    /// A server request that the client answers through [`Transport::respond`].
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
        /// Client request whose response stream carried this one. Only HTTP
        /// can tell; stdio multiplexes everything on one pipe.
        origin: Option<u64>,
    },
    /// The transport is permanently closed (process exit, EOF, ...).
    Closed(String),
}

#[derive(Debug, Default)]
struct TransportEventStats {
    dropped_notifications: AtomicU64,
    truncated_notification_params: AtomicU64,
    coalesced_tools_list_changed: AtomicU64,
}

fn should_log_rate_limited(count: u64) -> bool {
    count == 1 || count.is_power_of_two() || count.is_multiple_of(256)
}

struct LimitWriter {
    written: usize,
    limit: usize,
}

impl io::Write for LimitWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(buf.len());
        if self.written > self.limit {
            return Err(io::Error::other("notification params limit exceeded"));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Returns `true` if serializing `value` as compact JSON exceeds `limit` bytes.
///
/// Short-circuits as soon as `limit` is exceeded without buffering the payload.
pub(crate) fn json_exceeds_bytes(value: &Value, limit: usize) -> bool {
    let mut writer = LimitWriter { written: 0, limit };
    serde_json::to_writer(&mut writer, value).is_err()
}

/// Bounded sender for [`TransportEvent`]s.
///
/// * Ordinary notifications go through a bounded queue; overflowing entries
///   are dropped and counted rather than growing memory without bound.
/// * Notification `params` larger than [`MAX_NOTIFICATION_PARAMS_BYTES`] are
///   stripped before queueing, and overly long method names are dropped.
/// * Tool, prompt, and resource `list_changed` notifications are coalesced
///   out-of-band so bursts
///   occupy O(1) memory and cannot be starved by other notification floods.
/// * [`TransportEvent::Closed`] is delivered out-of-band and is never dropped
///   or delayed behind queued notifications.
#[derive(Debug, Clone)]
pub struct TransportEventSender {
    notifications: mpsc::Sender<TransportEvent>,
    requests: mpsc::Sender<TransportEvent>,
    client_answers_requests: Arc<AtomicBool>,
    closed: watch::Sender<Option<String>>,
    list_changed: watch::Sender<ListChangedCounts>,
    stats: Arc<TransportEventStats>,
}

/// Bounded receiver paired with [`TransportEventSender`].
#[derive(Debug)]
pub struct TransportEventReceiver {
    notifications: mpsc::Receiver<TransportEvent>,
    requests: mpsc::Receiver<TransportEvent>,
    client_answers_requests: Arc<AtomicBool>,
    closed: watch::Receiver<Option<String>>,
    list_changed: watch::Receiver<ListChangedCounts>,
    closed_emitted: bool,
    list_changed_seen: ListChangedCounts,
    stats: Arc<TransportEventStats>,
}

/// Creates a bounded transport event channel with `capacity` slots for
/// ordinary notifications (clamped to at least 1).
#[must_use]
pub fn transport_event_channel(capacity: usize) -> (TransportEventSender, TransportEventReceiver) {
    let (notifications_tx, notifications_rx) = mpsc::channel(capacity.max(1));
    let (requests_tx, requests_rx) = mpsc::channel(SERVER_REQUEST_QUEUE_CAP);
    let client_answers_requests = Arc::new(AtomicBool::new(false));
    let (closed_tx, closed_rx) = watch::channel(None);
    let (list_changed_tx, list_changed_rx) = watch::channel(ListChangedCounts::default());
    let stats = Arc::new(TransportEventStats::default());
    (
        TransportEventSender {
            notifications: notifications_tx,
            requests: requests_tx,
            client_answers_requests: Arc::clone(&client_answers_requests),
            closed: closed_tx,
            list_changed: list_changed_tx,
            stats: Arc::clone(&stats),
        },
        TransportEventReceiver {
            notifications: notifications_rx,
            requests: requests_rx,
            client_answers_requests,
            closed: closed_rx,
            list_changed: list_changed_rx,
            closed_emitted: false,
            list_changed_seen: ListChangedCounts::default(),
            stats,
        },
    )
}

impl TransportEventSender {
    /// Sends any [`TransportEvent`] using the bounded/coalescing policy.
    pub fn send(&self, event: TransportEvent) {
        match event {
            TransportEvent::Notification { method, params } => {
                self.send_notification(method, params);
            }
            TransportEvent::Request {
                id,
                method,
                params,
                origin,
            } => {
                let _ = self.try_send_request(&id, &method, params, origin);
            }
            TransportEvent::Closed(reason) => self.send_closed(reason),
        }
    }

    /// Hands an `elicitation/create` request to the client.
    ///
    /// Returns `false` when the transport has to answer the request itself:
    /// other methods, a client that cannot ask the user, or a full queue.
    pub(crate) fn try_send_request(
        &self,
        id: &RequestId,
        method: &str,
        params: Option<Value>,
        origin: Option<u64>,
    ) -> bool {
        if method != ELICITATION_CREATE_METHOD
            || !self.client_answers_requests.load(Ordering::Acquire)
        {
            return false;
        }
        let params =
            params.filter(|value| !json_exceeds_bytes(value, MAX_SERVER_REQUEST_PARAMS_BYTES));
        self.requests
            .try_send(TransportEvent::Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
                origin,
            })
            .is_ok()
    }

    /// Sends a server notification, applying size bounds, coalescing for
    /// `list_changed` notifications, and drop-on-full backpressure.
    pub fn send_notification(&self, method: String, params: Option<Value>) {
        if method.len() > MAX_NOTIFICATION_METHOD_BYTES {
            let dropped = self
                .stats
                .dropped_notifications
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if should_log_rate_limited(dropped) {
                tracing::warn!(
                    method_bytes = method.len(),
                    limit = MAX_NOTIFICATION_METHOD_BYTES,
                    dropped_total = dropped,
                    "dropping mcp notification with oversized method name"
                );
            }
            return;
        }
        if method == TOOLS_LIST_CHANGED_METHOD {
            self.stats
                .coalesced_tools_list_changed
                .fetch_add(1, Ordering::Relaxed);
        }
        let coalesced =
            self.list_changed
                .send_if_modified(|counts| match counts.slot_mut(&method) {
                    Some(count) => {
                        *count = count.wrapping_add(1);
                        true
                    }
                    None => false,
                });
        if coalesced {
            return;
        }
        let params = match params {
            Some(value) if json_exceeds_bytes(&value, MAX_NOTIFICATION_PARAMS_BYTES) => {
                let truncated = self
                    .stats
                    .truncated_notification_params
                    .fetch_add(1, Ordering::Relaxed)
                    + 1;
                if should_log_rate_limited(truncated) {
                    tracing::warn!(
                        method = %method,
                        limit = MAX_NOTIFICATION_PARAMS_BYTES,
                        truncated_total = truncated,
                        "dropping oversized mcp notification params"
                    );
                }
                None
            }
            other => other,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) = self
            .notifications
            .try_send(TransportEvent::Notification { method, params })
        {
            let dropped = self
                .stats
                .dropped_notifications
                .fetch_add(1, Ordering::Relaxed)
                + 1;
            if should_log_rate_limited(dropped) {
                tracing::warn!(
                    dropped_total = dropped,
                    "dropping mcp notification: bounded event queue saturated"
                );
            }
        }
    }

    /// Signals permanent transport closure. Never blocks and never drops.
    pub fn send_closed(&self, reason: String) {
        self.closed.send_if_modified(|slot| {
            if slot.is_none() {
                *slot = Some(reason);
                true
            } else {
                false
            }
        });
    }

    /// Total notifications dropped due to queue saturation or oversized method.
    #[must_use]
    pub fn dropped_notifications(&self) -> u64 {
        self.stats.dropped_notifications.load(Ordering::Relaxed)
    }

    /// Total notification `params` stripped for exceeding
    /// [`MAX_NOTIFICATION_PARAMS_BYTES`].
    #[must_use]
    pub fn truncated_notification_params(&self) -> u64 {
        self.stats
            .truncated_notification_params
            .load(Ordering::Relaxed)
    }

    /// Total `notifications/tools/list_changed` notifications observed.
    #[must_use]
    pub fn coalesced_tools_list_changed(&self) -> u64 {
        self.stats
            .coalesced_tools_list_changed
            .load(Ordering::Relaxed)
    }
}

impl TransportEventReceiver {
    /// Declares that the client answers `elicitation/create` itself.
    pub(crate) fn answer_requests(&self) {
        self.client_answers_requests.store(true, Ordering::Release);
    }

    /// Checks synchronously whether a `Closed` event is already pending.
    pub(crate) fn try_take_closed(&mut self) -> Option<String> {
        if self.closed_emitted {
            return None;
        }
        let reason = self.closed.borrow_and_update().clone()?;
        self.closed_emitted = true;
        Some(reason)
    }

    /// Receives the next event, always prioritizing [`TransportEvent::Closed`]
    /// ahead of any buffered notifications.
    ///
    /// Cancel-safe for use inside `tokio::select!`.
    pub async fn recv(&mut self) -> Option<TransportEvent> {
        let mut closed_open = true;
        let mut list_changed_open = true;
        let mut requests_open = true;
        let mut notifications_open = true;

        loop {
            if self.closed_emitted {
                return None;
            }
            if let Some(reason) = self.try_take_closed() {
                return Some(TransportEvent::Closed(reason));
            }
            let current_list_changed = *self.list_changed.borrow_and_update();
            if let Some(method) = self
                .list_changed_seen
                .take_next_change(current_list_changed)
            {
                return Some(TransportEvent::Notification {
                    method: method.to_owned(),
                    params: None,
                });
            }
            if !closed_open && !list_changed_open && !requests_open && !notifications_open {
                return None;
            }
            tokio::select! {
                biased;

                res = self.closed.changed(), if closed_open => {
                    if res.is_err() {
                        closed_open = false;
                    }
                }
                res = self.list_changed.changed(), if list_changed_open => {
                    if res.is_err() {
                        list_changed_open = false;
                    }
                }
                // Ahead of notifications, so that a cancellation never overtakes
                // the request it refers to.
                msg = self.requests.recv(), if requests_open => {
                    match msg {
                        Some(event) => return Some(event),
                        None => requests_open = false,
                    }
                }
                msg = self.notifications.recv(), if notifications_open => {
                    match msg {
                        Some(event) => return Some(event),
                        None => notifications_open = false,
                    }
                }
            }
        }
    }

    /// Total notifications dropped due to queue saturation or oversized method.
    #[must_use]
    pub fn dropped_notifications(&self) -> u64 {
        self.stats.dropped_notifications.load(Ordering::Relaxed)
    }

    /// Total notification `params` stripped for exceeding
    /// [`MAX_NOTIFICATION_PARAMS_BYTES`].
    #[must_use]
    pub fn truncated_notification_params(&self) -> u64 {
        self.stats
            .truncated_notification_params
            .load(Ordering::Relaxed)
    }
}

/// Protocol rules that differ between the standard transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportBinding {
    /// One shared channel: requests are cancelled with a notification.
    Stdio,
    /// One POST per request: modern requests are cancelled by closing the
    /// response, and parts of the body are mirrored into headers.
    StreamableHttp,
}

/// A bidirectional JSON-RPC channel to one MCP server.
#[async_trait]
pub trait Transport: Send + Sync + 'static {
    /// Sends a request and resolves with its `result`. A JSON-RPC `error`
    /// response is returned as [`crate::McpError::Rpc`]. Dropping the future
    /// abandons the request and releases any bookkeeping for it.
    async fn request(&self, id: u64, method: &str, params: Option<Value>) -> McpResult<Value>;

    /// Sends a notification.
    async fn notify(&self, method: &str, params: Option<Value>) -> McpResult<()>;

    /// Sends the reply to a server request received as
    /// [`TransportEvent::Request`].
    async fn respond(&self, _reply: Value) -> McpResult<()> {
        Ok(())
    }

    /// Keeps raw server output out of the log from now on, because the server
    /// may repeat what the user entered in a form.
    fn stop_logging_server_text(&self) {}

    /// Which transport rules apply to this channel.
    fn binding(&self) -> TransportBinding {
        TransportBinding::Stdio
    }

    /// Records the negotiated protocol version. HTTP sends it as a header on
    /// legacy requests, and both transports stop answering server-initiated
    /// requests once it is modern.
    fn set_protocol_version(&self, _version: &str) {}

    /// Replaces the tool parameters to mirror into headers (HTTP only).
    fn set_tool_header_bindings(&self, _bindings: ToolHeaderBindings) {}

    /// Starts receiving server messages that belong to no request. Called
    /// after each handshake in which the server advertised `listChanged`.
    ///
    /// Only Streamable HTTP needs this; other transports are always listening.
    fn open_server_stream(self: Arc<Self>) {}

    /// Stops what [`Self::open_server_stream`] started. Unlike after a
    /// shutdown, the stream can be opened again. Called after each handshake
    /// in which the server did not advertise `listChanged`.
    fn stop_server_stream(&self) {}

    /// Closes the stream while the server cannot be reached. Does nothing if
    /// [`Self::open_server_stream`] was not called.
    fn pause_server_stream(&self) {}

    /// Reopens a paused stream, because the server answered again. Does
    /// nothing if the stream is not paused.
    fn resume_server_stream(self: Arc<Self>) {}

    /// Gracefully terminates the connection. Idempotent.
    async fn shutdown(&self);

    /// Removes this connection's configured credentials from `text`, which may
    /// quote server output, before it is logged or shown.
    fn scrub(&self, text: &str) -> String {
        text.to_owned()
    }

    /// Recent diagnostic output (e.g. the stderr tail of a subprocess).
    fn diagnostics(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Maximum number of leading bytes retained from an oversized line so callers
/// (such as the stdio reader) can inspect the header (e.g. JSON-RPC `id`)
/// without buffering the entire line.
pub const OVERSIZED_PREFIX_BYTES: usize = 512;

/// Outcome of a bounded line read.
#[derive(Debug, PartialEq, Eq)]
pub enum LineRead {
    /// A complete line (without the trailing newline).
    Line(Vec<u8>),
    /// A line longer than the cap; its body was discarded. Holds the total
    /// byte length and up to `cap.min(OVERSIZED_PREFIX_BYTES)` leading bytes.
    Oversized { total: usize, prefix: Vec<u8> },
    /// End of stream with no pending bytes.
    Eof,
}

/// Reads one `\n`-terminated line holding at most `cap` bytes in memory.
///
/// Longer lines are consumed and discarded so a misbehaving server cannot
/// exhaust memory, while the stream stays correctly framed afterwards.
pub async fn read_line_capped<R>(reader: &mut R, cap: usize) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut overflow = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if total == 0 {
                return Ok(LineRead::Eof);
            }
            return Ok(if overflow {
                LineRead::Oversized { total, prefix: buf }
            } else {
                LineRead::Line(buf)
            });
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let chunk_len = newline.unwrap_or(available.len());
        total += chunk_len;
        if !overflow {
            if buf.len() + chunk_len > cap {
                overflow = true;
                let prefix_cap = cap.min(OVERSIZED_PREFIX_BYTES);
                if buf.len() < prefix_cap {
                    let take = (prefix_cap - buf.len()).min(chunk_len);
                    buf.extend_from_slice(&available[..take]);
                } else {
                    buf.truncate(prefix_cap);
                }
                buf.shrink_to_fit();
            } else {
                buf.extend_from_slice(&available[..chunk_len]);
            }
        }
        let consumed = newline.map_or(available.len(), |pos| pos + 1);
        reader.consume(consumed);
        if newline.is_some() {
            return Ok(if overflow {
                LineRead::Oversized { total, prefix: buf }
            } else {
                LineRead::Line(buf)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn reads_lines_and_eof() {
        let mut r = BufReader::new(&b"one\ntwo\r\nlast"[..]);
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"one".to_vec())
        );
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"two\r".to_vec())
        );
        assert_eq!(
            read_line_capped(&mut r, 64).await.unwrap(),
            LineRead::Line(b"last".to_vec())
        );
        assert_eq!(read_line_capped(&mut r, 64).await.unwrap(), LineRead::Eof);
    }

    #[tokio::test]
    async fn oversized_lines_are_discarded_and_framing_recovers() {
        let mut data = vec![b'x'; 100];
        data.extend_from_slice(b"\nok\n");
        let mut r = BufReader::with_capacity(8, &data[..]);
        assert_eq!(
            read_line_capped(&mut r, 10).await.unwrap(),
            LineRead::Oversized {
                total: 100,
                prefix: vec![b'x'; 10],
            }
        );
        assert_eq!(
            read_line_capped(&mut r, 10).await.unwrap(),
            LineRead::Line(b"ok".to_vec())
        );
    }

    #[tokio::test]
    async fn oversized_line_prefix_is_capped_at_oversized_prefix_bytes() {
        let mut data = Vec::with_capacity(2048);
        data.extend_from_slice(br#"{"jsonrpc":"2.0","id":7,"result":""#);
        data.extend(std::iter::repeat_n(b'a', 2000));
        data.extend_from_slice(b"\"}\nok\n");
        let mut r = BufReader::with_capacity(64, &data[..]);
        match read_line_capped(&mut r, 1024).await.unwrap() {
            LineRead::Oversized { total, prefix } => {
                assert_eq!(total, data.len() - b"\nok\n".len());
                assert_eq!(prefix.len(), OVERSIZED_PREFIX_BYTES);
                assert!(prefix.starts_with(br#"{"jsonrpc":"2.0","id":7,"result":""#));
            }
            other => panic!("expected Oversized, got {other:?}"),
        }
        assert_eq!(
            read_line_capped(&mut r, 1024).await.unwrap(),
            LineRead::Line(b"ok".to_vec())
        );
    }
}
