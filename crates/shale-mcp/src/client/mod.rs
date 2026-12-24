//! MCP client: era detection, handshake, tool, prompt and resource discovery,
//! and requests over any transport.
//!
//! A new server is first sent `server/discover`, which only modern servers
//! understand. Any answer that is not recognizably modern, or no answer, means
//! a legacy server, and the client falls back to `initialize`. The result is
//! kept for the lifetime of the client and rechecked if it stops working.

mod catalog;
mod connect;
mod event_loop;
mod input;
mod request;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use shale_core::{
    ConversationId, McpCatalog, McpCompletionRef, McpListFailure, McpPromptSpec, McpResourceSpec,
    McpResourceTemplateSpec, McpToolSpec, ToolCallOutput,
};
use tokio::sync::{Notify, watch};

use self::input::{CallOutcome, InputState};
use crate::context::{
    McpParts, McpPromptMessage, McpResourceContent, parse_completion_values, parse_prompt_messages,
    parse_resource_contents,
};
use crate::error::{McpError, McpResult};
use crate::http_stream::BackgroundRetries;
use crate::output::{error_output, format_scrubbed_tool_result, mark_schema_mismatch};
use crate::output_schema::{SchemaCheck, check_structured_content};
use crate::protocol::{HEADER_MISMATCH, is_modern_version};
use crate::subscription::{SubscribedLists, ToolSubscription};
use crate::transport::Transport;

pub(crate) use request::CancelNotifyOnDrop;

const MAX_LIST_PAGES: usize = 100;
/// Maximum number of unique tools retained from a single MCP server.
pub const MAX_TOOLS: usize = 500;
/// Maximum byte length accepted for a single tool name.
pub const MAX_TOOL_NAME_BYTES: usize = 256;
/// Maximum byte length retained for a single tool description.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 8 * 1024;
/// Maximum byte length retained for a tool title.
pub const MAX_TOOL_TITLE_BYTES: usize = 256;
/// Maximum serialized byte size accepted for a single tool's `inputSchema` or
/// `outputSchema`.
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
/// Maximum aggregate byte size of tool names, titles, descriptions, and schemas retained per server.
pub const MAX_TOTAL_TOOL_METADATA_BYTES: usize = 2 * 1024 * 1024;
/// Maximum entries retained from each prompt, resource, or template list.
pub const MAX_CATALOG_ENTRIES: usize = 500;
/// First protocol revision whose `completion/complete` accepts `context`.
const COMPLETION_CONTEXT_VERSION: &str = "2025-06-18";
/// Maximum bytes of a server log notification written to Shale's own log.
const MAX_SERVER_LOG_PREVIEW_BYTES: usize = 1024;
const MAX_CURSOR_BYTES: usize = 4096;
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);
/// Default coalescing debounce window applied to `list_changed` notifications.
pub const DEFAULT_LIST_CHANGED_DEBOUNCE: Duration = Duration::from_millis(150);
/// Default wait for an answer to the `server/discover` probe. Some legacy
/// servers ignore unknown requests, so this delays their first connection.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Timeouts and coalescing parameters applied to protocol requests made by the client itself.
#[derive(Debug, Clone, Copy)]
pub struct ClientOptions {
    /// Wait for the era probe, capped by `initialize_timeout`.
    pub probe_timeout: Duration,
    pub initialize_timeout: Duration,
    pub list_timeout: Duration,
    pub list_changed_debounce: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            initialize_timeout: Duration::from_secs(10),
            list_timeout: Duration::from_secs(10),
            list_changed_debounce: DEFAULT_LIST_CHANGED_DEBOUNCE,
        }
    }
}

/// The tool call a request belongs to, used to attribute server prompts.
#[derive(Debug, Clone)]
pub(crate) struct CallContext {
    pub(crate) tool_name: String,
    pub(crate) conversation_id: Option<ConversationId>,
}

/// Transport health classification returned alongside a tool call output.
#[derive(Debug, Clone)]
pub(crate) enum CallHealth {
    Healthy,
    /// The server could not be reached or could not start a session. It says
    /// nothing about how a running server behaves, so it never disconnects it.
    Unavailable,
    TransientFailure(String),
    FatalFailure(String),
}

impl CallHealth {
    /// Classifies a failed request.
    pub(crate) fn of_error(err: &McpError) -> Self {
        let reason = err.to_string();
        match err {
            // The connection is fine; only this request needs wider consent.
            McpError::InsufficientScope(_) => Self::Healthy,
            McpError::Closed(_) | McpError::Unauthorized | McpError::UnsupportedVersion(_) => {
                Self::FatalFailure(reason)
            }
            // `Http` means that no connection could be made.
            // `Auth` means that the token could not be refreshed, so nothing was sent.
            McpError::Http(_)
            | McpError::Auth(_)
            | McpError::HttpStatus {
                status: 502..=504, ..
            }
            | McpError::NotConnected(_)
            | McpError::SessionExpired
            | McpError::SessionUnavailable(_) => Self::Unavailable,
            _ => Self::TransientFailure(reason),
        }
    }
}

#[derive(Default)]
struct ClientState {
    tools: Vec<McpToolSpec>,
    closed: Option<String>,
    /// Why background attempts to reach the server ended. Only a new
    /// session or a successful request clears it, and only the user or a tool
    /// call can cause one.
    stopped: Option<String>,
    /// Background refreshes in a row that failed.
    background_retries: BackgroundRetries,
    protocol_version: Option<String>,
    server_name: Option<String>,
    supports_tools: bool,
    prompts: Vec<McpPromptSpec>,
    resources: Vec<McpResourceSpec>,
    resource_templates: Vec<McpResourceTemplateSpec>,
    /// Error of the latest request for each list that failed, by list name.
    list_errors: BTreeMap<&'static str, String>,
    supports_prompts: bool,
    supports_resources: bool,
    supports_completions: bool,
    /// A modern server that offers `list_changed` for a list to subscribers.
    subscribable: SubscribedLists,
}

/// Counts refreshes requested for the prompt and resource lists.
#[derive(Debug, Clone, Copy, Default)]
struct CatalogRequests {
    prompts: u64,
    resources: u64,
}

/// The tool-list subscription of a modern connection.
#[derive(Default)]
struct SubscriptionSlot {
    active: Option<ToolSubscription>,
    /// Set by `close` so a concurrent renegotiation cannot reopen it.
    closed: bool,
}

/// A connected MCP server.
pub struct McpClient {
    server_id: String,
    transport: Arc<dyn Transport>,
    next_id: Arc<AtomicU64>,
    options: ClientOptions,
    state: Mutex<ClientState>,
    progress_notifiers: Mutex<HashMap<u64, Arc<Notify>>>,
    input: InputState,
    /// Number of times the session was replaced.
    session_generation: AtomicU64,
    subscription: Mutex<SubscriptionSlot>,
    /// Session generation that the cached tool list came from.
    tools_generation: AtomicU64,
    /// Wakes the event loop after the session was replaced, or after the
    /// server answered again.
    session_replaced: Arc<Notify>,
    /// Asks the event loop to check the server after a call or the tool
    /// subscription did not reach it.
    unreachable_call: Arc<Notify>,
    reinit: tokio::sync::Mutex<()>,
    changes: watch::Sender<u64>,
    catalog_requests: watch::Sender<CatalogRequests>,
    /// Session generation that the prompt and resource lists came from, or
    /// [`CATALOG_BUSY`] while they are being refreshed.
    catalog_generation: AtomicU64,
}

/// Value of [`McpClient::catalog_generation`] during a refresh.
const CATALOG_BUSY: u64 = u64::MAX;

impl fmt::Debug for McpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.state);
        f.debug_struct("McpClient")
            .field("server_id", &self.server_id)
            .field("protocol_version", &state.protocol_version)
            .field("server_name", &state.server_name)
            .field("tool_count", &state.tools.len())
            .field("closed", &state.closed.is_some())
            .finish()
    }
}

impl McpClient {
    /// Identifier of the configured server.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// Negotiated protocol version.
    #[must_use]
    pub fn protocol_version(&self) -> Option<String> {
        lock(&self.state).protocol_version.clone()
    }

    /// The modern revision in use, or `None` for a legacy session.
    fn modern_version(&self) -> Option<String> {
        self.protocol_version().filter(|v| is_modern_version(v))
    }

    /// Whether the server was reached through the legacy `initialize` handshake.
    pub(crate) fn is_legacy(&self) -> bool {
        self.protocol_version()
            .is_some_and(|v| !is_modern_version(&v))
    }

    /// Name the server reported in `serverInfo`.
    #[must_use]
    pub fn server_name(&self) -> Option<String> {
        lock(&self.state).server_name.clone()
    }

    /// Snapshot of the discovered tools.
    #[must_use]
    pub fn tools(&self) -> Vec<McpToolSpec> {
        lock(&self.state).tools.clone()
    }

    /// Whether the server currently exposes a tool with this exact name.
    #[must_use]
    pub fn has_tool(&self, name: &str) -> bool {
        lock(&self.state).tools.iter().any(|t| t.name == name)
    }

    /// Snapshot of the discovered prompts and resources.
    ///
    /// Filled in the background after connecting; [`Self::subscribe`] reports
    /// each change. Failure texts are the server's own words; use
    /// [`McpManager::catalog`](crate::McpManager::catalog) for display.
    #[must_use]
    pub fn catalog(&self) -> McpCatalog {
        let state = lock(&self.state);
        McpCatalog {
            prompts: state.prompts.clone(),
            resources: state.resources.clone(),
            resource_templates: state.resource_templates.clone(),
            completion_server_ids: state
                .supports_completions
                .then(|| self.server_id.clone())
                .into_iter()
                .collect(),
            list_failures: state
                .list_errors
                .iter()
                .map(|(list, error)| McpListFailure {
                    server_id: self.server_id.clone(),
                    list: (*list).to_owned(),
                    error: error.clone(),
                })
                .collect(),
        }
    }

    /// Reason the connection closed, if it did.
    #[must_use]
    pub fn closed_reason(&self) -> Option<String> {
        lock(&self.state).closed.clone()
    }

    /// Why Shale stopped trying to reach the server, if it did. Unlike after
    /// [`Self::closed_reason`], a tool call still tries again.
    #[must_use]
    pub fn stopped_reason(&self) -> Option<String> {
        lock(&self.state).stopped.clone()
    }

    /// Recent transport diagnostics (stderr tail for stdio servers).
    #[must_use]
    pub fn diagnostics(&self) -> Vec<String> {
        self.transport.diagnostics()
    }

    /// Receiver bumped whenever tools, prompts, or resources change or the
    /// connection closes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn bump(&self) {
        self.changes.send_modify(|v| *v += 1);
    }

    fn notify_progress(&self, token: u64) {
        let notifier = lock(&self.progress_notifiers).get(&token).cloned();
        if let Some(notify) = notifier {
            notify.notify_one();
        }
    }

    /// Expands a prompt through `prompts/get`.
    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> McpResult<McpParts<McpPromptMessage>> {
        let params = json!({"name": name, "arguments": arguments});
        let result = self
            .request("prompts/get", Some(params), timeout, None)
            .await;
        self.note_answer(&result);
        parse_prompt_messages(&result?)
            .ok_or_else(|| McpError::Protocol("prompts/get result has no `messages`".into()))
    }

    /// Reads a resource through `resources/read`.
    pub async fn read_resource(
        &self,
        uri: &str,
        timeout: Duration,
    ) -> McpResult<McpParts<McpResourceContent>> {
        let result = self
            .request("resources/read", Some(json!({"uri": uri})), timeout, None)
            .await;
        self.note_answer(&result);
        parse_resource_contents(&result?)
            .ok_or_else(|| McpError::Protocol("resources/read result has no `contents`".into()))
    }

    /// Requests argument suggestions through `completion/complete`.
    ///
    /// Returns no suggestions when the server lacks the `completions` capability.
    pub async fn complete_argument(
        &self,
        reference: &McpCompletionRef,
        argument_name: &str,
        value: &str,
        context: &BTreeMap<String, String>,
    ) -> McpResult<Vec<String>> {
        let supports_context = {
            let state = lock(&self.state);
            if !state.supports_completions {
                return Ok(Vec::new());
            }
            // Revisions are ISO dates, so string order is release order.
            state
                .protocol_version
                .as_deref()
                .is_some_and(|version| version >= COMPLETION_CONTEXT_VERSION)
        };
        let reference = match reference {
            McpCompletionRef::Prompt { name } => json!({"type": "ref/prompt", "name": name}),
            McpCompletionRef::ResourceTemplate { uri_template } => {
                json!({"type": "ref/resource", "uri": uri_template})
            }
        };
        let mut params = json!({
            "ref": reference,
            "argument": {"name": argument_name, "value": value},
        });
        if supports_context && !context.is_empty() {
            params["context"] = json!({"arguments": context});
        }
        let result = self
            .request(
                "completion/complete",
                Some(params),
                self.options.list_timeout,
                None,
            )
            .await?;
        Ok(parse_completion_values(&result))
    }

    /// Invokes `tools/call` and classifies transport health for [`crate::McpManager`].
    ///
    /// Restricted to `pub(crate)` so external callers cannot bypass the
    /// approval gate in [`crate::McpManager`]. Failures never surface as `Err`:
    /// they become error outputs so the model can react.
    ///
    /// `output_schema` is the tool's declared `outputSchema`. A successful
    /// result that does not conform to it is marked as an error.
    pub(crate) async fn call_tool_checked(
        &self,
        call: &CallContext,
        arguments: Value,
        timeout: Duration,
        output_schema: Option<&Value>,
    ) -> (ToolCallOutput, CallHealth) {
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let params = json!({"name": call.tool_name, "arguments": arguments});
        let result = match self.call_with_input(params, timeout, call).await {
            CallOutcome::Finished(result) => result,
            // The server is fine; the call just cannot go on.
            CallOutcome::Stopped(reason) => {
                if !self.input.is_disconnected() {
                    self.note_reachable();
                }
                return (error_output(reason), CallHealth::Healthy);
            }
        };
        match result {
            Ok(result) => {
                self.note_reachable();
                (
                    self.checked_output(&call.tool_name, &result, output_schema),
                    CallHealth::Healthy,
                )
            }
            Err(McpError::Rpc { code, message })
                if code == HEADER_MISMATCH && self.modern_version().is_some() =>
            {
                // The headers came from a stale tool definition. Fetch the new
                // one but do not resend: the user approved this call against
                // the old definition.
                self.note_reachable();
                if let Err(err) = self.refresh_tools().await {
                    let error = self.input.loggable(&err);
                    tracing::warn!(server = %self.server_id, error = %error, "tool refresh failed");
                }
                (
                    error_output(format!(
                        "{message} (the tool definition may have changed; the tool list was \
                         refreshed, so the call can be tried again)"
                    )),
                    CallHealth::Healthy,
                )
            }
            Err(
                McpError::Rpc { message, .. } | McpError::UrlElicitationRequired { message, .. },
            ) => {
                self.note_reachable();
                (error_output(message), CallHealth::Healthy)
            }
            Err(err @ McpError::EraChanged(_)) => {
                self.note_reachable();
                (
                    error_output(format!("tool call failed: {err}")),
                    CallHealth::Healthy,
                )
            }
            Err(McpError::Timeout(after)) => {
                let msg = format!("tool call failed: timed out after {}s", after.as_secs_f32());
                (error_output(&msg), CallHealth::TransientFailure(msg))
            }
            Err(err @ McpError::ResponseLost(_)) => (
                error_output(format!(
                    "tool call failed: {err}; the request may still have taken effect on the \
                     server, so check before calling the tool again"
                )),
                CallHealth::of_error(&err),
            ),
            Err(err) => {
                let health = CallHealth::of_error(&err);
                if matches!(health, CallHealth::Unavailable) && self.stopped_reason().is_none() {
                    self.unreachable_call.notify_one();
                }
                (error_output(format!("tool call failed: {err}")), health)
            }
        }
    }

    /// Turns the result of `tools/call` into an output, and marks it as an error
    /// if it does not conform to the tool's `output_schema`.
    fn checked_output(
        &self,
        name: &str,
        result: &Value,
        output_schema: Option<&Value>,
    ) -> ToolCallOutput {
        let mut output = format_scrubbed_tool_result(result, |text| self.transport.scrub(text));
        // A result the tool already reports as failed need not conform.
        if !output.is_error
            && let Some(schema) = output_schema
        {
            // Checked on the raw result: `output` drops structured
            // content that is too large to store. Like there, `null`
            // means that the tool returned no structured content.
            let content = result.get("structuredContent").filter(|c| !c.is_null());
            match check_structured_content(schema, content) {
                SchemaCheck::Conforms => {}
                SchemaCheck::Unverified => tracing::warn!(
                    server = %self.server_id,
                    tool = %name,
                    "mcp outputSchema could not be fully evaluated; \
                     structured result was not verified"
                ),
                SchemaCheck::Mismatch(reason) => {
                    output = mark_schema_mismatch(output, &reason);
                }
            }
        }
        output
    }

    /// Shuts the transport down and marks the client closed.
    pub async fn close(&self) {
        // Before the shutdown, which can take a while.
        self.input.disconnect();
        let subscription = {
            let mut slot = lock(&self.subscription);
            slot.closed = true;
            slot.active.take()
        };
        if let Some(subscription) = subscription {
            subscription.stop().await;
        }
        self.transport.shutdown().await;
        self.mark_closed("disconnected");
    }

    fn mark_closed(&self, reason: &str) {
        self.input.disconnect();
        {
            let mut state = lock(&self.state);
            if state.closed.is_none() {
                state.closed = Some(reason.to_owned());
            }
        }
        self.bump();
    }
}
