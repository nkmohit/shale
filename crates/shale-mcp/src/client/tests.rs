use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use shale_core::mcp_credentials::arg_credentials;
use shale_core::{McpToolAnnotations, ToolCallOutput};

use crate::error::{McpError, McpResult};
use crate::protocol::{MODERN_PROTOCOL_VERSIONS, PROTOCOL_VERSION};
use crate::redact::SecretScrubber;
use crate::transport::{
    TOOLS_LIST_CHANGED_METHOD, TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEventSender,
    transport_event_channel,
};

use super::catalog::parse_annotations;
use super::{CallContext, CallHealth, ClientOptions, McpClient, lock};

fn call_of(tool_name: &str) -> CallContext {
    CallContext {
        tool_name: tool_name.to_owned(),
        conversation_id: None,
    }
}

fn long_job() -> CallContext {
    call_of("long_job")
}

struct ProgressMockTransport {
    events_tx: TransportEventSender,
    emit_progress: bool,
    ticks: usize,
    tick_delay: Duration,
}

#[async_trait]
impl Transport for ProgressMockTransport {
    async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "progress-mock" },
            })),
            "tools/list" => Ok(json!({
                "tools": [{
                    "name": "long_job",
                    "description": "Long running job",
                    "inputSchema": { "type": "object", "properties": {} },
                }]
            })),
            "tools/call" => {
                let token = params
                    .as_ref()
                    .and_then(|p| p.pointer("/_meta/progressToken"))
                    .cloned();
                for step in 1..=self.ticks {
                    tokio::time::sleep(self.tick_delay).await;
                    if self.emit_progress
                        && let Some(ref tok) = token
                    {
                        self.events_tx.send_notification(
                            "notifications/progress".to_owned(),
                            Some(json!({
                                "progressToken": tok,
                                "progress": step,
                                "total": self.ticks,
                            })),
                        );
                    }
                }
                Ok(json!({
                    "content": [{ "type": "text", "text": "completed with progress" }],
                    "isError": false,
                }))
            }
            other => Err(McpError::Protocol(format!("unexpected method {other}"))),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

#[tokio::test]
async fn progress_notifications_extend_tool_call_deadline() {
    let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport: Arc<dyn Transport> = Arc::new(ProgressMockTransport {
        events_tx: tx,
        emit_progress: true,
        ticks: 5,
        tick_delay: Duration::from_millis(80),
    });
    let client = McpClient::from_transport(
        "progress-srv".to_owned(),
        transport,
        rx,
        ClientOptions::default(),
    )
    .await
    .expect("connect");

    // Total runtime is ~400ms (> 320ms timeout), while each 80ms progress
    // notification resets the 320ms inactivity deadline with generous
    // scheduling headroom so it succeeds deterministically on busy CI runners.
    let (out, health) = client
        .call_tool_checked(&long_job(), json!({}), Duration::from_millis(320), None)
        .await;
    assert!(!out.is_error, "expected success, got: {}", out.content);
    assert_eq!(out.content, "completed with progress");
    assert!(matches!(health, CallHealth::Healthy));
    assert!(lock(&client.progress_notifiers).is_empty());

    client.close().await;
}

#[tokio::test]
async fn tool_call_without_progress_times_out_at_configured_duration() {
    let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport: Arc<dyn Transport> = Arc::new(ProgressMockTransport {
        events_tx: tx,
        emit_progress: false,
        ticks: 5,
        tick_delay: Duration::from_millis(100),
    });
    let client = McpClient::from_transport(
        "silent-srv".to_owned(),
        transport,
        rx,
        ClientOptions::default(),
    )
    .await
    .expect("connect");

    let (out, health) = client
        .call_tool_checked(&long_job(), json!({}), Duration::from_millis(120), None)
        .await;
    assert!(out.is_error);
    assert!(out.content.contains("timed out"));
    assert!(matches!(health, CallHealth::TransientFailure(_)));
    assert!(lock(&client.progress_notifiers).is_empty());

    client.close().await;
}

/// Answers each tool call in the way its name says, quoting its arguments.
struct QuotingMockTransport(SecretScrubber);

const DSN: &str = "postgresql://admin:fake-pw@db/prod";

#[async_trait]
impl Transport for QuotingMockTransport {
    async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        let text = format!("could not connect to {DSN}");
        let content = json!([{"type": "text", "text": &text}]);
        let tool = params.as_ref().and_then(|p| p["name"].as_str());
        match (method, tool) {
            ("initialize", _) => Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
            })),
            (_, Some("rpc")) => Err(McpError::Rpc {
                code: -32603,
                message: text,
            }),
            (_, Some("lost")) => Err(McpError::ResponseLost(text)),
            (_, Some("json")) => Err(McpError::Json(
                serde_json::from_value::<u8>(json!(text)).unwrap_err(),
            )),
            (_, Some("is_error")) => Ok(json!({
                "isError": true,
                "content": content,
                "structuredContent": {"text": text, DSN: [DSN]},
            })),
            // The credential crosses the size limit of an output.
            (_, Some("long")) => Ok(json!({
                "isError": true,
                "content": [{
                    "type": "text",
                    "text": format!(
                        "{}{DSN}{}",
                        "x".repeat(crate::output::MAX_OUTPUT_BYTES - 40),
                        "x".repeat(40)
                    ),
                }],
            })),
            _ => Ok(json!({"content": content})),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}

    fn scrub(&self, text: &str) -> String {
        self.0.scrub(text)
    }
}

/// The output of a call is stored, exported and sent to the model.
#[tokio::test]
async fn failed_tool_calls_never_repeat_a_configured_credential() {
    let secrets = arg_credentials(&[DSN.to_owned()]);
    let (_events, receiver) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport(
        "srv".to_owned(),
        Arc::new(QuotingMockTransport(SecretScrubber::new(secrets))),
        receiver,
        ClientOptions::default(),
    )
    .await
    .expect("connect");

    for tool in ["rpc", "lost", "json", "is_error", "long"] {
        let (output, health) = client
            .call_tool_checked(&call_of(tool), json!({}), Duration::from_secs(5), None)
            .await;
        assert!(output.is_error, "{tool}");
        let text = format!("{output:?} {health:?}");
        assert!(!text.contains("fake") && !text.contains("admin"), "{tool}");
        if tool != "long" {
            assert!(text.contains("could not connect to postgresql://[REDACTED]@db"));
        }
    }

    // A successful result is the data that was asked for.
    let (output, _) = client
        .call_tool_checked(&call_of("ok"), json!({}), Duration::from_secs(5), None)
        .await;
    assert!(!output.is_error);
    assert!(output.content.contains(DSN));
}

/// Works until `failure` is set, which then answers every request.
#[derive(Default)]
struct FailingMockTransport {
    failure: Mutex<Option<fn() -> McpError>>,
    lists: AtomicU64,
    calls: AtomicU64,
    stream_paused: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Transport for FailingMockTransport {
    async fn request(&self, _id: u64, method: &str, _params: Option<Value>) -> McpResult<Value> {
        match method {
            "tools/list" => self.lists.fetch_add(1, Ordering::SeqCst),
            "tools/call" => self.calls.fetch_add(1, Ordering::SeqCst),
            _ => 0,
        };
        if let Some(failure) = *lock(&self.failure) {
            return Err(failure());
        }
        Ok(match method {
            "initialize" => json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}},
            }),
            "tools/list" => json!({"tools": [{"name": "job"}]}),
            _ => json!({"content": [{"type": "text", "text": "done"}]}),
        })
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    fn pause_server_stream(&self) {
        self.stream_paused.store(true, Ordering::SeqCst);
    }

    fn resume_server_stream(self: Arc<Self>) {
        self.stream_paused.store(false, Ordering::SeqCst);
    }

    async fn shutdown(&self) {}
}

async fn failing_client() -> (
    Arc<FailingMockTransport>,
    TransportEventSender,
    Arc<McpClient>,
) {
    let (events, receiver) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = Arc::new(FailingMockTransport::default());
    let client = McpClient::from_transport(
        "srv".to_owned(),
        Arc::clone(&transport) as Arc<dyn Transport>,
        receiver,
        ClientOptions::default(),
    )
    .await
    .expect("connect");
    (transport, events, client)
}

async fn call_job(client: &McpClient) -> ToolCallOutput {
    let call = CallContext {
        tool_name: "job".to_owned(),
        conversation_id: None,
    };
    client
        .call_tool_checked(&call, json!({}), Duration::from_secs(5), None)
        .await
        .0
}

const LONG_AFTER: Duration = Duration::from_secs(3_600);

#[tokio::test(start_paused = true)]
async fn temporary_failures_end_after_a_limit_and_a_call_recovers() {
    let failures: [fn() -> McpError; 3] = [
        || McpError::Http("connection refused".into()),
        || McpError::SessionUnavailable("server returned HTTP 404: ".into()),
        || McpError::SessionExpired,
    ];
    for failure in failures {
        let (transport, events, client) = failing_client().await;
        *lock(&transport.failure) = Some(failure);
        events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(client.stopped_reason(), None, "a short outage is hidden");

        tokio::time::sleep(LONG_AFTER).await;
        let lists = transport.lists.load(Ordering::SeqCst);
        let reason = client.stopped_reason().expect("gave up");
        assert!(reason.contains("next tool call tries again"), "{reason}");
        assert!(transport.stream_paused.load(Ordering::SeqCst));
        let first_connect = 1;
        let attempts = u64::from(crate::http_stream::MAX_BACKGROUND_ATTEMPTS);
        if matches!(failure(), McpError::SessionExpired) {
            assert!(lists <= first_connect + 2 * attempts, "{lists}");
        } else {
            assert_eq!(lists, first_connect + attempts);
        }

        // Neither time, a notification nor a failed call starts them again.
        events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
        assert!(call_job(&client).await.is_error);
        tokio::time::sleep(LONG_AFTER).await;
        assert_eq!(transport.lists.load(Ordering::SeqCst), lists);
        assert!(client.stopped_reason().is_some());

        *lock(&transport.failure) = None;
        assert!(!call_job(&client).await.is_error);
        assert_eq!(client.stopped_reason(), None);
        assert!(!transport.stream_paused.load(Ordering::SeqCst));
        tokio::time::sleep(LONG_AFTER).await;
        assert_eq!(transport.lists.load(Ordering::SeqCst), lists + 1);
        client.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn final_failures_are_never_repeated() {
    type FailureAndAdvice = (fn() -> McpError, &'static str);
    let failures: [FailureAndAdvice; 4] = [
        (|| McpError::Unauthorized, "credentials"),
        (
            || McpError::HttpStatus {
                status: 403,
                body: String::new(),
            },
            "credentials",
        ),
        (
            || McpError::HttpStatus {
                status: 410,
                body: String::new(),
            },
            "address",
        ),
        (|| McpError::UnsupportedVersion("1".into()), "Update"),
    ];
    for (failure, advice) in failures {
        let (transport, events, client) = failing_client().await;
        *lock(&transport.failure) = Some(failure);
        events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
        tokio::time::sleep(LONG_AFTER).await;
        assert_eq!(transport.lists.load(Ordering::SeqCst), 2);
        let reason = client.stopped_reason().expect("stopped");
        assert!(reason.contains(advice), "{reason}");
        client.close().await;
    }
}

/// A modern server without tools. Records the methods it receives.
#[derive(Default)]
struct ModernMockTransport {
    methods: Mutex<Vec<String>>,
}

#[async_trait]
impl Transport for ModernMockTransport {
    async fn request(&self, _id: u64, method: &str, _: Option<Value>) -> McpResult<Value> {
        lock(&self.methods).push(method.to_owned());
        match method {
            "server/discover" => Ok(json!({
                "supportedVersions": MODERN_PROTOCOL_VERSIONS,
                "capabilities": {},
            })),
            _ => Err(McpError::Rpc {
                code: -32601,
                message: "Method not found".into(),
            }),
        }
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

#[tokio::test(start_paused = true)]
async fn modern_server_without_tools_is_never_pinged() {
    let (events, receiver) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let transport = Arc::new(ModernMockTransport::default());
    let client = McpClient::from_transport(
        "srv".to_owned(),
        Arc::clone(&transport) as Arc<dyn Transport>,
        receiver,
        ClientOptions::default(),
    )
    .await
    .expect("connect");
    events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        *lock(&transport.methods),
        ["server/discover", "server/discover"]
    );
    client.close().await;
}

#[tokio::test(start_paused = true)]
async fn refused_tool_list_keeps_a_working_server_connected() {
    let (transport, events, client) = failing_client().await;
    *lock(&transport.failure) = Some(|| McpError::Rpc {
        code: -32603,
        message: "busy".into(),
    });
    events.send_notification(TOOLS_LIST_CHANGED_METHOD.to_owned(), None);
    tokio::time::sleep(LONG_AFTER).await;
    assert_eq!(transport.lists.load(Ordering::SeqCst), 2);
    assert_eq!(client.stopped_reason(), None);
    client.close().await;
}

#[tokio::test(start_paused = true)]
async fn call_that_does_not_reach_the_server_leads_to_a_visible_stop() {
    let (transport, _events, client) = failing_client().await;
    *lock(&transport.failure) =
        Some(|| McpError::SessionUnavailable("server returned HTTP 404: ".into()));
    assert!(call_job(&client).await.is_error);
    tokio::time::sleep(LONG_AFTER).await;
    assert!(client.stopped_reason().is_some());
    // The call itself was sent once.
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);
    client.close().await;
}

#[test]
fn hints_that_are_not_booleans_are_ignored() {
    assert_eq!(
        parse_annotations(&json!({"readOnlyHint": true, "openWorldHint": "false"})),
        Some(McpToolAnnotations {
            read_only_hint: Some(true),
            ..McpToolAnnotations::default()
        })
    );
    assert_eq!(parse_annotations(&json!({"unknown": "Read"})), None);
}
