//! Background tasks that handle messages from the server.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;

use crate::error::{McpError, McpResult};
use crate::redact::scrubbed_json_preview;
use crate::transport::{
    PROMPTS_LIST_CHANGED_METHOD, RESOURCES_LIST_CHANGED_METHOD, TOOLS_LIST_CHANGED_METHOD,
    TransportEvent, TransportEventReceiver,
};

use super::{CATALOG_BUSY, CatalogRequests, MAX_SERVER_LOG_PREVIEW_BYTES, McpClient, lock};

type RefreshFuture = Pin<Box<dyn Future<Output = McpResult<()>> + Send>>;

pub(super) async fn event_loop(
    weak_client: std::sync::Weak<McpClient>,
    mut events: TransportEventReceiver,
    debounce: Duration,
) {
    let mut tools_dirty = false;
    let mut debounce_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;
    let mut refresh_fut: Option<RefreshFuture> = None;
    let Some((session_replaced, unreachable_call)) = weak_client.upgrade().map(|client| {
        (
            Arc::clone(&client.session_replaced),
            Arc::clone(&client.unreachable_call),
        )
    }) else {
        return;
    };

    loop {
        if let Some(reason) = events.try_take_closed() {
            drop(refresh_fut);
            if let Some(client) = weak_client.upgrade() {
                client.mark_closed(&reason);
            }
            return;
        }

        tokio::select! {
            maybe_event = events.recv() => {
                let Some(event) = maybe_event else {
                    return;
                };
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                match event {
                    TransportEvent::Closed(reason) => {
                        drop(refresh_fut);
                        client.mark_closed(&reason);
                        return;
                    }
                    TransportEvent::Request { id, params, origin, .. } => {
                        client.answer_elicitation(id, params.as_ref(), origin);
                    }
                    TransportEvent::Notification { method, params } => match method.as_str() {
                        "notifications/cancelled" => {
                            // Ends a question of the server, or its tool-list
                            // subscription. Ids that match neither are ignored.
                            client.input.cancel_server_request(params.as_ref());
                            if let Some(subscription) = &lock(&client.subscription).active {
                                subscription.cancelled_by_server(params.as_ref());
                            }
                        }
                        "notifications/elicitation/complete" => {
                            client.input.complete_url(params.as_ref());
                        }
                        TOOLS_LIST_CHANGED_METHOD => {
                            tools_dirty = true;
                            if refresh_fut.is_none() && debounce_sleep.is_none() {
                                debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                            }
                        }
                        PROMPTS_LIST_CHANGED_METHOD => client.request_catalog_refresh(true, false),
                        RESOURCES_LIST_CHANGED_METHOD => {
                            client.request_catalog_refresh(false, true);
                        }
                        "notifications/subscriptions/acknowledged" => {
                            let missed_changes = lock(&client.subscription)
                                .active
                                .as_ref()
                                .is_some_and(|s| s.acknowledged(params.as_ref()));
                            if missed_changes {
                                client.request_catalog_refresh(true, true);
                                tools_dirty = true;
                                if refresh_fut.is_none() && debounce_sleep.is_none() {
                                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                                }
                            }
                        }
                        "notifications/progress" => {
                            if let Some(token) = params
                                .as_ref()
                                .and_then(|p| p.get("progressToken"))
                                .and_then(|v| {
                                    v.as_u64().or_else(|| {
                                        v.as_str().and_then(|s| s.parse::<u64>().ok())
                                    })
                                })
                            {
                                client.notify_progress(token);
                            }
                        }
                        "notifications/message" => {
                            // Without the text once the server knows what the user
                            // entered in a form, because it may repeat that.
                            let level = params
                                .as_ref()
                                .and_then(|p| p.get("level"))
                                .and_then(Value::as_str)
                                .filter(|level| level.len() <= 16)
                                .unwrap_or("unknown");
                            if client.input.withholds_server_text() {
                                tracing::debug!(server = %client.server_id, level, "mcp server log");
                            } else if tracing::enabled!(tracing::Level::DEBUG) {
                                let preview = params.map_or_else(String::new, |params| {
                                    scrubbed_json_preview(
                                        &params,
                                        MAX_SERVER_LOG_PREVIEW_BYTES,
                                        |text| client.transport.scrub(text),
                                    )
                                });
                                tracing::debug!(
                                    server = %client.server_id,
                                    params = %preview,
                                    "mcp server log"
                                );
                            }
                        }
                        _ => {}
                    },
                }
            }

            () = session_replaced.notified() => {
                // A running refresh is checked for staleness when it ends. A
                // pause after a failure is cut short: the server is back.
                if refresh_fut.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }

            () = unreachable_call.notified() => {
                // Does not cut a pause short, so that calls during an outage do
                // not use up the background attempts.
                tools_dirty = true;
                if refresh_fut.is_none() && debounce_sleep.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }

            () = async {
                if let Some(sleep) = debounce_sleep.as_mut() {
                    sleep.as_mut().await;
                }
            }, if debounce_sleep.is_some() && refresh_fut.is_none() => {
                debounce_sleep = None;
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                if client.stopped_reason().is_some() {
                    // Kept for when a call or the user reaches the server.
                    tools_dirty = true;
                    continue;
                }
                if !std::mem::take(&mut tools_dirty) && !client.tools_are_stale() {
                    continue;
                }
                refresh_fut = Some(Box::pin(async move { client.refresh_in_background().await }));
            }

            res = async {
                if let Some(fut) = refresh_fut.as_mut() {
                    fut.as_mut().await
                } else {
                    std::future::pending().await
                }
            }, if refresh_fut.is_some() => {
                refresh_fut = None;
                let Some(client) = weak_client.upgrade() else {
                    return;
                };
                let failure = match res {
                    Ok(()) if client.tools_are_stale() => Some(McpError::SessionExpired),
                    Ok(()) => None,
                    Err(err) => {
                        let error = client.transport.scrub(&client.input.loggable(&err));
                        tracing::warn!(server = %client.server_id, error = %error, "tool refresh failed");
                        Some(err)
                    }
                };
                match failure {
                    // The server works, it only refused this request.
                    Some(McpError::Rpc { .. } | McpError::UrlElicitationRequired { .. }) => {
                        client.note_reachable();
                    }
                    Some(err) => {
                        tools_dirty = true;
                        debounce_sleep = client
                            .note_background_failure(&err)
                            .map(|pause| Box::pin(tokio::time::sleep(pause)));
                        continue;
                    }
                    None => {}
                }
                if tools_dirty && debounce_sleep.is_none() {
                    debounce_sleep = Some(Box::pin(tokio::time::sleep(debounce)));
                }
            }
        }
    }
}

/// Re-lists prompts and resources when asked, one refresh at a time.
///
/// Runs apart from [`event_loop`] so a slow catalog cannot hold back a
/// `tools/list` refresh. Ends when the client is dropped or closed.
pub(super) async fn catalog_loop(
    weak_client: std::sync::Weak<McpClient>,
    mut requests: watch::Receiver<CatalogRequests>,
    debounce: Duration,
) {
    let mut handled = CatalogRequests::default();
    let mut first = true;
    let mut repeats_replaced = false;
    while requests.changed().await.is_ok() {
        if !std::mem::take(&mut first) {
            tokio::time::sleep(debounce).await;
        }
        let requested = *requests.borrow_and_update();
        let Some(client) = weak_client.upgrade() else {
            return;
        };
        if client.closed_reason().is_some() {
            return;
        }
        client
            .catalog_generation
            .store(CATALOG_BUSY, Ordering::Release);
        let oldest_generation = AtomicU64::new(u64::MAX);
        let prompts = async {
            if requested.prompts != handled.prompts {
                client.refresh_prompts_from(&oldest_generation).await
            } else {
                Ok(())
            }
        };
        let resources = async {
            if requested.resources != handled.resources {
                client.refresh_resources_from(&oldest_generation).await
            } else {
                Ok(())
            }
        };
        let (prompts, resources) = tokio::join!(prompts, resources);
        let all_listed = prompts.is_ok() && resources.is_ok();
        for (list, result) in [("prompts", prompts), ("resources", resources)] {
            if let Err(err) = result {
                tracing::warn!(server = %client.server_id, list, error = %client.input.loggable(&err), "mcp list refresh failed");
            }
        }
        // A list from a session that was replaced meanwhile is fetched again, but only once
        // in a row: the server may end the session on every one of these requests.
        let current = client.session_generation.load(Ordering::Acquire);
        let listed = oldest_generation.into_inner().min(current);
        repeats_replaced = all_listed && listed != current && !repeats_replaced;
        let listed = if repeats_replaced { listed } else { current };
        client.catalog_generation.store(listed, Ordering::Release);
        client.refresh_replaced_catalog();
        handled = requested;
    }
}
