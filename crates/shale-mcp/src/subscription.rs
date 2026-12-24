//! Live list updates from modern servers through `subscriptions/listen`.
//!
//! From `2026-07-28` a server sends the `list_changed` notifications for tools,
//! prompts and resources only to clients that opened a subscription. The subscription is one long-running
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
use crate::error::{ErrorLogPolicy, FailureKind, McpError, McpResult};
use crate::http_stream::BackgroundRetries;
use crate::jsonrpc::codes;
use crate::protocol::with_request_meta;
use crate::redact::scrub_strings;
use crate::transport::{Transport, TransportBinding};

const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";
/// First pause before reopening a subscription; doubles on repeated failure.
const MIN_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
/// A subscription that lasted this long was working, so the next pause is
/// short again. Proxies commonly close idle streams.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// The lists whose changes a server reports, and which Shale subscribes to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SubscribedLists {
    pub tools: bool,
    pub prompts: bool,
    pub resources: bool,
}

impl SubscribedLists {
    pub fn any(self) -> bool {
        self.tools || self.prompts || self.resources
    }

    /// The subscribed lists by their name in `subscriptions/listen`.
    fn names(self) -> impl Iterator<Item = &'static str> {
        [
            (self.tools, "toolsListChanged"),
            (self.prompts, "promptsListChanged"),
            (self.resources, "resourcesListChanged"),
        ]
        .into_iter()
        .filter_map(|(subscribed, name)| subscribed.then_some(name))
    }
}

/// The `subscriptions/listen` request currently in flight.
struct Current {
    id: u64,
    /// An earlier subscription ended, so changes may have been missed.
    reopened: bool,
    /// The server confirmed the subscription, so it worked at least once.
    acknowledged: bool,
    /// The server reports none of the changes, so reopening is pointless.
    declined: bool,
    /// Wakes the task when the subscription ended without a response.
    ended: Arc<Notify>,
}

#[derive(Default)]
struct State {
    current: Option<Current>,
    /// Not kept open until the server answers a request again.
    paused: bool,
    /// The server does not offer the subscription, so it is not opened again.
    ended_for_good: bool,
}

/// What the task needs to open the subscription.
#[derive(Clone)]
struct Listener {
    server_id: String,
    transport: Arc<dyn Transport>,
    next_id: Arc<AtomicU64>,
    version: String,
    lists: SubscribedLists,
    /// Client capabilities, which every modern request repeats.
    capabilities: Value,
    /// Asks the client to check whether the server still works.
    check_server: Arc<Notify>,
    log_policy: ErrorLogPolicy,
    state: Arc<Mutex<State>>,
}

/// Keeps a list subscription open until stopped or dropped.
pub(crate) struct ToolSubscription {
    task: JoinHandle<()>,
    listener: Listener,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state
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
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        server_id: String,
        transport: Arc<dyn Transport>,
        next_id: Arc<AtomicU64>,
        version: String,
        lists: SubscribedLists,
        capabilities: Value,
        check_server: Arc<Notify>,
        log_policy: ErrorLogPolicy,
    ) -> Self {
        let listener = Listener {
            server_id,
            transport,
            next_id,
            version,
            lists,
            capabilities,
            check_server,
            log_policy,
            state: Arc::new(Mutex::new(State::default())),
        };
        let task = tokio::spawn(keep_open(listener.clone(), false));
        Self { task, listener }
    }

    /// Closes the subscription while the server cannot be reached.
    pub fn pause(&mut self) {
        self.task.abort();
        let mut state = lock(&self.listener.state);
        state.current = None;
        state.paused = true;
    }

    /// Opens the subscription again if it was paused, or if its task gave up
    /// after too many failures.
    pub fn resume(&mut self) {
        {
            let mut state = lock(&self.listener.state);
            if !std::mem::take(&mut state.paused) || state.ended_for_good {
                return;
            }
        }
        self.task = tokio::spawn(keep_open(self.listener.clone(), true));
    }

    /// Handles `notifications/subscriptions/acknowledged`. Returns `true` if
    /// the lists must be read again because changes may have been missed.
    pub fn acknowledged(&self, params: Option<&Value>) -> bool {
        let mut state = lock(&self.listener.state);
        let Some(current) = state.current.as_mut() else {
            return false;
        };
        let id = params.and_then(|p| p.get("_meta")?.get(META_SUBSCRIPTION_ID));
        if !is_id(id, current.id) {
            return false;
        }
        let confirmed = params.and_then(|p| p.get("notifications"));
        let accepted = self.listener.lists.names().any(|name| {
            confirmed
                .and_then(|n| n.get(name))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        if accepted {
            current.acknowledged = true;
        } else {
            current.declined = true;
            current.ended.notify_one();
        }
        accepted && current.reopened
    }

    /// Handles `notifications/cancelled`, with which a stdio server ends a
    /// subscription.
    pub fn cancelled_by_server(&self, params: Option<&Value>) {
        if let Some(current) = lock(&self.listener.state).current.as_ref()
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

async fn keep_open(listener: Listener, mut reopened: bool) {
    let Listener {
        server_id,
        transport,
        next_id,
        version,
        lists,
        capabilities,
        check_server,
        log_policy,
        state,
    } = listener;
    let mut short_lived = 0u32;
    let mut failed_opens = BackgroundRetries::default();
    let mut check_requested = false;
    loop {
        // Every attempt is a new request, so it needs a new id.
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let ended = Arc::new(Notify::new());
        lock(&state).current = Some(Current {
            id,
            reopened,
            acknowledged: false,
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
        let requested: serde_json::Map<String, Value> = lists
            .names()
            .map(|name| (name.to_owned(), Value::Bool(true)))
            .collect();
        let params = with_request_meta(
            Some(json!({"notifications": requested})),
            &version,
            &capabilities,
        );
        let opened_at = Instant::now();
        let response = tokio::select! {
            response = transport.request(id, "subscriptions/listen", Some(params)) => Some(response),
            () = ended.notified() => None,
        };
        // Logged below, and a server may echo credentials.
        let response = response.map(|response| {
            let scrub = |text: &str| transport.scrub(text);
            response
                .map(|result| scrub_strings(&result, &scrub))
                .map_err(|err| err.scrubbed(scrub))
        });
        let (acknowledged, declined) = lock(&state)
            .current
            .as_ref()
            .map_or((false, false), |c| (c.acknowledged, c.declined));
        if declined {
            tracing::debug!(server = %server_id, "mcp server does not report list changes");
            lock(&state).ended_for_good = true;
            return; // the guard cancels the useless subscription
        }
        if let Some(guard) = cancel_on_drop.as_mut() {
            guard.disarm();
        }
        reopened = true;
        let lasted = opened_at.elapsed() >= STABLE_AFTER;
        if acknowledged || lasted {
            let outcome = loggable_outcome(response.as_ref(), &log_policy);
            tracing::debug!(server = %server_id, %outcome, "mcp tool subscription ended; reopening");
            failed_opens.reset();
            check_requested = false;
            short_lived = if lasted {
                0
            } else {
                short_lived.saturating_add(1)
            };
            tokio::time::sleep(reconnect_delay(short_lived)).await;
            continue;
        }

        let outcome = loggable_outcome(response.as_ref(), &log_policy);
        tracing::debug!(server = %server_id, %outcome, "mcp tool subscription could not be opened");
        if response.as_ref().is_some_and(is_not_offered) {
            lock(&state).ended_for_good = true;
            return;
        }
        // Whether the server itself still works is for the client to find out.
        // If it does not, the client pauses this task and tells the user.
        if !std::mem::replace(&mut check_requested, true) {
            check_server.notify_one();
        }
        let pause = match failure_kind(response.as_ref()) {
            FailureKind::Temporary => failed_opens.next_pause(None),
            FailureKind::Final => {
                // Not `paused`: `resume` runs whenever the server answers, and would
                // ask again at once for as long as only this request is refused. If the
                // check finds that the whole server refuses, the client pauses the
                // subscription itself, so it still comes back later.
                tracing::debug!(server = %server_id, "mcp server refused the tool subscription");
                return;
            }
        };
        let Some(pause) = pause else {
            tracing::debug!(
                server = %server_id,
                "giving up on the mcp tool subscription until the next successful call"
            );
            lock(&state).paused = true;
            return;
        };
        tokio::time::sleep(pause).await;
    }
}

/// Describes for the log how a subscription ended. A result is never shown,
/// because it is text of the server and says nothing about the cause.
fn loggable_outcome(response: Option<&McpResult<Value>>, log_policy: &ErrorLogPolicy) -> String {
    match response {
        None => "ended without a response".to_owned(),
        Some(Ok(_)) => "the server sent a result".to_owned(),
        Some(Err(err)) => log_policy.loggable(err),
    }
}

/// Pause before subscribing again after `short_lived` brief ones in a row.
fn reconnect_delay(short_lived: u32) -> Duration {
    MIN_RECONNECT_DELAY
        .saturating_mul(1 << short_lived.saturating_sub(1).min(16))
        .min(MAX_RECONNECT_DELAY)
}

/// Whether the server answered that it has no such subscription. Over HTTP
/// that is a `404` with a JSON-RPC body. A plain `404` or another error page
/// may come from a proxy whose backend is restarting.
fn is_not_offered(response: &McpResult<Value>) -> bool {
    matches!(
        response,
        Err(McpError::Rpc {
            code: codes::METHOD_NOT_FOUND | codes::INVALID_PARAMS,
            ..
        } | McpError::HttpStatus {
            status: 405 | 501,
            ..
        })
    )
}

/// Whether a subscription that was never confirmed may work later.
fn failure_kind(response: Option<&McpResult<Value>>) -> FailureKind {
    match response {
        // An error such as "internal error" says nothing about later attempts.
        None | Some(Ok(_) | Err(McpError::Rpc { .. })) => FailureKind::Temporary,
        Some(Err(err)) => FailureKind::of_error(err),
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
    fn the_log_does_not_repeat_what_the_user_entered() {
        let refused = Err(McpError::Rpc {
            code: -32603,
            message: "no folder named hunter2".into(),
        });
        let ended = Ok(json!({"note": "hunter2"}));
        let clients_policy = ErrorLogPolicy::default();
        let log_policy = clients_policy.clone();
        assert!(loggable_outcome(Some(&refused), &log_policy).contains("no folder"));

        clients_policy.withhold_server_text();
        assert_eq!(
            loggable_outcome(Some(&refused), &log_policy),
            "JSON-RPC error -32603"
        );
        for response in [Some(&refused), Some(&ended), None] {
            assert!(!loggable_outcome(response, &log_policy).contains("hunter2"));
        }
    }

    #[test]
    fn refusals_are_final_but_failures_are_retried() {
        let rpc = |code| {
            Err(McpError::Rpc {
                code,
                message: String::new(),
            })
        };
        let status = |status| {
            Err(McpError::HttpStatus {
                status,
                body: String::new(),
            })
        };
        for refusal in [rpc(-32601), rpc(-32602), status(405), status(501)] {
            assert!(is_not_offered(&refusal), "{refusal:?}");
        }
        for refusal in [
            Err(McpError::Closed("gone".into())),
            Err(McpError::Unauthorized),
            status(403),
        ] {
            assert!(!is_not_offered(&refusal), "{refusal:?}");
            assert_eq!(failure_kind(Some(&refusal)), FailureKind::Final);
        }
        for failure in [
            rpc(-32603),
            status(404),
            status(503),
            Err(McpError::Http("reset".into())),
        ] {
            assert!(!is_not_offered(&failure), "{failure:?}");
            assert_eq!(failure_kind(Some(&failure)), FailureKind::Temporary);
        }
    }
}
