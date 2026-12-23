//! Live tool-list updates from modern servers through `subscriptions/listen`.
//!
//! From `2026-07-28` a server sends `notifications/tools/list_changed` only to
//! clients that opened a subscription. The subscription is one long-running
//! request: over HTTP its response is an event stream, over stdio its
//! notifications share stdout. Either way the transport forwards them to the
//! client's event loop like any other notification. This module only keeps the
//! request open.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::client::CancelNotifyOnDrop;
use crate::error::McpError;
use crate::jsonrpc::codes;
use crate::protocol::with_request_meta;
use crate::transport::{Transport, TransportBinding};

const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// First pause before reopening a subscription; doubles on repeated failure.
const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
/// A subscription that lasted this long was working, so the next pause is
/// short again. Proxies commonly close idle streams.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// The `subscriptions/listen` request currently in flight.
struct Current {
    id: u64,
    /// An earlier subscription ended, so changes may have been missed.
    reopened: bool,
    /// The server does not report tool changes, so reopening is pointless.
    declined: bool,
    /// Wakes the task when the subscription ended without a response.
    ended: Arc<Notify>,
}

/// Keeps a tool-list subscription open until stopped or dropped.
pub(crate) struct ToolSubscription {
    task: JoinHandle<()>,
    current: Arc<Mutex<Option<Current>>>,
}

fn lock(current: &Mutex<Option<Current>>) -> MutexGuard<'_, Option<Current>> {
    current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether `value` is the JSON-RPC id `id`, in number or string form.
fn is_id(value: Option<&Value>, id: u64) -> bool {
    value.is_some_and(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            == Some(id)
    })
}

impl ToolSubscription {
    pub fn start(
        server_id: String,
        transport: Arc<dyn Transport>,
        next_id: Arc<AtomicU64>,
        version: String,
    ) -> Self {
        let current = Arc::new(Mutex::new(None));
        let task = tokio::spawn(keep_open(
            server_id,
            transport,
            next_id,
            version,
            Arc::clone(&current),
        ));
        Self { task, current }
    }

    /// Handles `notifications/subscriptions/acknowledged`. Returns `true` if
    /// the tool list must be read again because changes may have been missed.
    pub fn acknowledged(&self, params: Option<&Value>) -> bool {
        let mut slot = lock(&self.current);
        let Some(current) = slot.as_mut() else {
            return false;
        };
        let id = params.and_then(|p| p.get("_meta")?.get(META_SUBSCRIPTION_ID));
        if !is_id(id, current.id) {
            return false;
        }
        let accepted = params
            .and_then(|p| p.pointer("/notifications/toolsListChanged"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !accepted {
            current.declined = true;
            current.ended.notify_one();
        }
        accepted && current.reopened
    }

    /// Handles `notifications/cancelled`, with which a stdio server ends a
    /// subscription.
    pub fn cancelled_by_server(&self, params: Option<&Value>) {
        if let Some(current) = lock(&self.current).as_ref()
            && is_id(params.and_then(|p| p.get("requestId")), current.id)
        {
            current.ended.notify_one();
        }
    }

    /// Ends the subscription and waits until its response stream is released.
    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for ToolSubscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn keep_open(
    server_id: String,
    transport: Arc<dyn Transport>,
    next_id: Arc<AtomicU64>,
    version: String,
    current: Arc<Mutex<Option<Current>>>,
) {
    let mut reopened = false;
    let mut failures = 0u32;
    loop {
        // Every attempt is a new request, so it needs a new id.
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let ended = Arc::new(Notify::new());
        *lock(&current) = Some(Current {
            id,
            reopened,
            declined: false,
            ended: Arc::clone(&ended),
        });
        // Aborting this task drops the request, which closes the stream over
        // HTTP. Stdio servers have to be told.
        let mut cancel_on_drop =
            (transport.binding() == TransportBinding::Stdio).then(|| CancelNotifyOnDrop {
                transport: Arc::clone(&transport),
                id,
                reason: "unsubscribed",
                armed: true,
            });
        let params = with_request_meta(
            Some(json!({"notifications": {"toolsListChanged": true}})),
            &version,
        );
        let opened_at = Instant::now();
        let response = tokio::select! {
            response = transport.request(id, "subscriptions/listen", Some(params)) => Some(response),
            () = ended.notified() => None,
        };
        if lock(&current).as_ref().is_some_and(|c| c.declined) {
            tracing::debug!(server = %server_id, "mcp server does not report tool list changes");
            return; // the guard cancels the useless subscription
        }
        if let Some(guard) = cancel_on_drop.as_mut() {
            guard.disarm();
        }
        if let Some(Err(err)) = &response
            && !is_worth_retrying(err)
        {
            tracing::debug!(server = %server_id, error = %err, "mcp tool subscription not available");
            return;
        }
        tracing::debug!(server = %server_id, ?response, "mcp tool subscription ended; reopening");
        failures = if opened_at.elapsed() >= STABLE_AFTER {
            0
        } else {
            failures.saturating_add(1)
        };
        reopened = true;
        tokio::time::sleep(reconnect_delay(failures)).await;
    }
}

/// Pause before the next attempt after `failures` short-lived ones in a row.
fn reconnect_delay(failures: u32) -> Duration {
    MIN_RECONNECT_DELAY
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(MAX_RECONNECT_DELAY)
}

/// Whether a failed subscription may succeed later on the same connection.
fn is_worth_retrying(err: &McpError) -> bool {
    match err {
        McpError::Closed(_) | McpError::Unauthorized | McpError::UnsupportedVersion(_) => false,
        // The next ordinary request renegotiates, which starts a new
        // subscription if the server still supports one.
        McpError::VersionRejected { .. } => false,
        McpError::Rpc { code, .. } => {
            !matches!(*code, codes::METHOD_NOT_FOUND | codes::INVALID_PARAMS)
        }
        McpError::HttpStatus { status, .. } => *status >= 500 || matches!(*status, 408 | 429),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_delay_doubles_up_to_the_limit() {
        assert_eq!(reconnect_delay(0), MIN_RECONNECT_DELAY);
        assert_eq!(reconnect_delay(1), MIN_RECONNECT_DELAY);
        assert_eq!(reconnect_delay(3), MIN_RECONNECT_DELAY * 4);
        assert_eq!(reconnect_delay(u32::MAX), MAX_RECONNECT_DELAY);
    }

    #[test]
    fn refusals_are_final_but_failures_are_retried() {
        let rpc = |code| McpError::Rpc {
            code,
            message: String::new(),
        };
        let status = |status| McpError::HttpStatus {
            status,
            body: String::new(),
        };
        assert!(!is_worth_retrying(&rpc(-32601)));
        assert!(!is_worth_retrying(&status(405)));
        assert!(!is_worth_retrying(&McpError::Closed("gone".into())));
        assert!(is_worth_retrying(&rpc(-32603)));
        assert!(is_worth_retrying(&status(503)));
        assert!(is_worth_retrying(&McpError::Http("reset".into())));
    }
}
