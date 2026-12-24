//! Sends requests, with cancellation, progress and one retry after a change of era.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::{MAX_MCP_TOOL_TIMEOUT_SECS, USER_CANCELLED_REASON};
use tokio::sync::Notify;

use crate::error::{FailureKind, McpError, McpResult};
use crate::protocol::{ResultType, no_common_version, result_type, with_request_meta};
use crate::transport::{Transport, TransportBinding};

use super::{CANCEL_NOTIFY_TIMEOUT, CallContext, McpClient, lock};

/// Sends `notifications/cancelled` if dropped while still armed.
///
/// Used so abandoning an in-flight JSON-RPC request (Stop drops the
/// `tools/call` future) tells the server to stop. The guard is disarmed when
/// the request completes or times out, so those paths keep their own reason.
pub(crate) struct CancelNotifyOnDrop {
    pub transport: Arc<dyn Transport>,
    pub id: u64,
    pub reason: &'static str,
    pub armed: bool,
}

impl CancelNotifyOnDrop {
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelNotifyOnDrop {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let transport = Arc::clone(&self.transport);
        let id = self.id;
        let reason = self.reason;
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let _task = handle.spawn(async move {
            let params = json!({"requestId": id, "reason": reason});
            let _ = tokio::time::timeout(
                CANCEL_NOTIFY_TIMEOUT,
                transport.notify("notifications/cancelled", Some(params)),
            )
            .await;
        });
    }
}

const MAX_PROGRESS_EXTENDED_TIMEOUT: Duration = Duration::from_secs(MAX_MCP_TOOL_TIMEOUT_SECS);

/// Removes a request's progress notifier when the in-flight request completes,
/// times out, or is cancelled on drop.
struct ProgressWaiterGuard<'a> {
    notifiers: &'a Mutex<HashMap<u64, Arc<Notify>>>,
    pub(super) id: u64,
}

impl Drop for ProgressWaiterGuard<'_> {
    fn drop(&mut self) {
        lock(self.notifiers).remove(&self.id);
    }
}

impl McpClient {
    /// Sends one request without session recovery.
    ///
    /// Dropping this future while a cancellable request is in flight sends
    /// `notifications/cancelled` with reason [`USER_CANCELLED_REASON`]. A
    /// timeout still sends reason `"timeout"` and does not also emit the
    /// user-cancel notification. A lost response sends reason
    /// `"response lost"`.
    ///
    /// When `call` is set, the request is a tool call: a `_meta.progressToken`
    /// matching the JSON-RPC request id is attached and each matching
    /// `notifications/progress` resets the inactivity deadline up to [`MAX_PROGRESS_EXTENDED_TIMEOUT`].
    /// The deadline does not run while the server waits for the user.
    ///
    /// This is the one way for a server's error to enter the client, so its text
    /// is scrubbed here. Errors are logged, shown, stored, exported and sent to
    /// the model.
    pub(super) async fn request_once(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancellable: bool,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        self.request_unscrubbed(method, params, timeout, cancellable, call)
            .await
            .map_err(|err| err.scrubbed(|text| self.transport.scrub(text)))
    }

    async fn request_unscrubbed(
        &self,
        method: &str,
        mut params: Option<Value>,
        timeout: Duration,
        cancellable: bool,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut cancel_on_drop = cancellable.then(|| CancelNotifyOnDrop {
            transport: Arc::clone(&self.transport),
            id,
            reason: USER_CANCELLED_REASON,
            armed: true,
        });

        let outcome = if let Some(call) = call {
            if let Some(Value::Object(ref mut map)) = params {
                match map.get_mut("_meta") {
                    Some(Value::Object(meta)) => {
                        meta.entry("progressToken").or_insert_with(|| json!(id));
                    }
                    _ => {
                        map.insert("_meta".to_owned(), json!({ "progressToken": id }));
                    }
                }
            }
            let progress_notify = Arc::new(Notify::new());
            lock(&self.progress_notifiers).insert(id, Arc::clone(&progress_notify));
            let _progress_guard = ProgressWaiterGuard {
                notifiers: &self.progress_notifiers,
                id,
            };
            let active_call = self.input.begin_call(id, call);
            let mut waiting_for_user = active_call.waiting_for_user();
            let mut waiting_since: Option<tokio::time::Instant> = None;
            let mut hard_deadline =
                tokio::time::Instant::now() + MAX_PROGRESS_EXTENDED_TIMEOUT.max(timeout);
            let mut req_fut = self.transport.request(id, method, params);
            let mut deadline = Box::pin(tokio::time::sleep(timeout));
            let mut at_cap = deadline.deadline() >= hard_deadline;
            loop {
                tokio::select! {
                    result = &mut req_fut => break Ok(result),
                    () = &mut deadline, if waiting_since.is_none() => break Err(()),
                    Ok(()) = waiting_for_user.changed() => {
                        let now = tokio::time::Instant::now();
                        let waiting = *waiting_for_user.borrow_and_update() > 0;
                        match (waiting, waiting_since) {
                            (true, None) => waiting_since = Some(now),
                            (false, Some(since)) => {
                                // The user's time is not the server's: give the
                                // call a fresh window and move the cap along.
                                waiting_since = None;
                                hard_deadline += now - since;
                                let next = (now + timeout).min(hard_deadline);
                                at_cap = next >= hard_deadline;
                                deadline.as_mut().reset(next);
                            }
                            _ => {}
                        }
                    }
                    () = progress_notify.notified(), if !at_cap => {
                        let next = (tokio::time::Instant::now() + timeout).min(hard_deadline);
                        if next >= hard_deadline {
                            at_cap = true;
                        }
                        deadline.as_mut().reset(next);
                    }
                }
            }
        } else {
            tokio::time::timeout(timeout, self.transport.request(id, method, params))
                .await
                .map_err(|_| ())
        };

        match outcome {
            Ok(Err(err @ McpError::ResponseLost(_))) => {
                // The server may still be working on the request. The guard
                // stays armed so that a Stop during this wait also cancels.
                if cancellable {
                    self.notify_cancelled(id, "response lost").await;
                }
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                Err(err)
            }
            Ok(result) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if method == "initialize" {
                    result
                } else {
                    result.map_err(McpError::into_plain_rpc)
                }
            }
            Err(()) => {
                if let Some(guard) = cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if cancellable {
                    self.notify_cancelled(id, "timeout").await;
                }
                Err(McpError::Timeout(timeout))
            }
        }
    }

    async fn notify_cancelled(&self, id: u64, reason: &str) {
        let params = json!({"requestId": id, "reason": reason});
        let _ = tokio::time::timeout(
            CANCEL_NOTIFY_TIMEOUT,
            self.transport
                .notify("notifications/cancelled", Some(params)),
        )
        .await;
    }

    /// Sends one request under the negotiated protocol era.
    async fn request_in_era(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        let Some(version) = self.modern_version() else {
            return self.request_once(method, params, timeout, true, call).await;
        };
        // Over HTTP, dropping the request closes its response stream, which is
        // how a modern request is cancelled. Only stdio needs a notification.
        let cancellable = self.transport.binding() == TransportBinding::Stdio;
        let params = with_request_meta(params, &version, &self.input.capabilities());
        let send = || self.request_once(method, Some(params.clone()), timeout, cancellable, call);
        let result = match send().await {
            // A modern stream cannot be resumed, so the specification wants the
            // request to be issued again with a new id. A tool call is not: the
            // user approved one call, and the lost one may have been carried out.
            Err(McpError::ResponseLost(reason)) if method != "tools/call" => {
                tracing::debug!(server = %self.server_id, method, %reason, "repeating mcp request");
                send().await?
            }
            other => other?,
        };
        if result_type(&result)? == ResultType::InputRequired && method != "tools/call" {
            return Err(McpError::Protocol(format!(
                "server returned an `input_required` result for `{method}`"
            )));
        }
        Ok(result)
    }

    /// Sends a request, transparently renegotiating once if an HTTP session
    /// expired or the server no longer accepts the negotiated version. In both
    /// cases the server refused the request without acting on it.
    ///
    /// It also renegotiates if the server refused the request because it now
    /// speaks the other era. A `tools/call` is then not repeated but fails with
    /// [`McpError::EraChanged`], because that refusal is only inferred.
    pub(super) async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<Value> {
        self.request_with_generation(method, params, timeout, call)
            .await
            .map(|(result, _)| result)
    }

    /// Like [`Self::request`], and also returns the session generation that
    /// answered. If the session was replaced meanwhile, it may be an older one.
    pub(super) async fn request_with_generation(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        call: Option<&CallContext>,
    ) -> McpResult<(Value, u64)> {
        let generation = self.session_generation.load(Ordering::Acquire);
        let sent = self
            .request_in_era(method, params.clone(), timeout, call)
            .await;
        match sent {
            Ok(result) => return Ok((result, generation)),
            Err(McpError::SessionExpired | McpError::VersionRejected { .. }) => {
                self.reinitialize(generation, self.is_legacy()).await?;
            }
            Err(err) if self.era_changed(&err, generation).await => {
                if let Err(failure) = self.reinitialize(generation, false).await {
                    let error = self.input.loggable(&failure);
                    tracing::debug!(server = %self.server_id, %error, "mcp renegotiation failed");
                    return Err(err);
                }
                if method == "tools/call" {
                    return Err(McpError::EraChanged(err.to_string()));
                }
            }
            Err(err) => return Err(err),
        }
        let generation = self.session_generation.load(Ordering::Acquire);
        match self.request_in_era(method, params, timeout, call).await {
            Err(McpError::VersionRejected { supported }) => Err(no_common_version(&supported)),
            other => other.map(|result| (result, generation)),
        }
    }

    /// Records that the server answered a request in the current session.
    pub(super) fn note_reachable(&self) {
        let (was_stopped, had_failures) = {
            let mut state = lock(&self.state);
            (
                state.stopped.take().is_some(),
                state.background_retries.reset(),
            )
        };
        Arc::clone(&self.transport).resume_server_stream();
        if let Some(subscription) = &mut lock(&self.subscription).active {
            subscription.resume();
        }
        if was_stopped || had_failures {
            // Repeats a refresh that failed meanwhile.
            self.session_replaced.notify_one();
        }
        if was_stopped {
            self.bump();
        }
        self.refresh_replaced_catalog();
    }

    /// Records that the server is reachable if `result` is an answer from it.
    pub(super) fn note_answer(&self, result: &McpResult<Value>) {
        if matches!(result, Ok(_) | Err(McpError::Rpc { .. })) {
            self.note_reachable();
        }
    }

    /// Records a failed background refresh. Returns the pause before the next
    /// one, or `None` when Shale stops trying and shows the user why.
    pub(super) fn note_background_failure(&self, err: &McpError) -> Option<Duration> {
        // The refresh finds out when the server is back, so the stream does not
        // have to ask as well.
        self.transport.pause_server_stream();
        if let Some(subscription) = &mut lock(&self.subscription).active {
            subscription.pause();
        }
        let pause = {
            let mut state = lock(&self.state);
            let pause = match FailureKind::of_error(err) {
                FailureKind::Temporary => state.background_retries.next_pause(None),
                FailureKind::Final => None,
            };
            if pause.is_none() {
                state.stopped = Some(err.stopped_message());
            }
            pause
        };
        if pause.is_none() {
            self.bump();
        }
        pause
    }
}
