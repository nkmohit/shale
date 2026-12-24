//! End-to-end tests for user input requested by MCP servers (issue #480).

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use shale_core::{
    ConversationId, ElicitationKind, ElicitationRequest, ElicitationResponse, McpServerConfig,
    ToolCallOutput, ToolCallRecord,
};
use shale_mcp::{DEFAULT_CALL_TIMEOUT, McpManager};
use support::{StdioFixture, eventually, http_config};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(10);

async fn connected(mut config: McpServerConfig) -> McpManager {
    config.name = "Team Files".to_owned();
    let manager = McpManager::new();
    let id = config.id.clone();
    manager.upsert_server(config).await;
    manager.connect(&id).await.unwrap();
    manager
}

async fn stdio_manager(fx: &StdioFixture) -> McpManager {
    connected(fx.config("files", &["--elicit"])).await
}

/// `input_required` results exist only in the modern revision.
async fn modern_stdio_manager(fx: &StdioFixture) -> McpManager {
    connected(fx.config("files", &["--elicit", "--era", "modern"])).await
}

/// Starts an approved call and returns its future output.
fn call(
    manager: &McpManager,
    conversation: ConversationId,
    tool: &str,
) -> JoinHandle<ToolCallOutput> {
    let record = ToolCallRecord::pending("files", tool, json!({"path": "a.txt"}));
    let id = manager
        .request_approval_for_conversation(conversation, record)
        .unwrap();
    manager.approve(id).unwrap();
    let manager = manager.clone();
    tokio::spawn(async move {
        manager
            .await_and_execute(id, DEFAULT_CALL_TIMEOUT)
            .await
            .unwrap()
            .output
            .unwrap()
    })
}

async fn next_request(manager: &McpManager) -> ElicitationRequest {
    let mut pending = manager.elicitations().subscribe();
    let requests = tokio::time::timeout(WAIT, pending.wait_for(|r| !r.is_empty()))
        .await
        .expect("no elicitation arrived")
        .unwrap();
    requests[0].clone()
}

fn workspace(value: &str) -> ElicitationResponse {
    ElicitationResponse::Accept {
        content: BTreeMap::from([("workspace".to_owned(), json!(value))]),
    }
}

async fn output(call: JoinHandle<ToolCallOutput>) -> ToolCallOutput {
    tokio::time::timeout(WAIT, call).await.unwrap().unwrap()
}

#[tokio::test]
async fn form_requests_are_attributed_and_answered() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    assert!(fx.log_contains(r#"capabilities {"elicitation":{"form":{},"url":{}}}"#));

    let conversation = ConversationId::new();
    for (response, expected) in [
        (
            workspace("design"),
            json!({"action": "accept", "content": {"workspace": "design"}}),
        ),
        (ElicitationResponse::Decline, json!({"action": "decline"})),
        (ElicitationResponse::Cancel, json!({"action": "cancel"})),
    ] {
        let running = call(&manager, conversation, "ask_form");
        let request = next_request(&manager).await;
        assert_eq!(request.server_id, "files");
        assert_eq!(request.server_name, "Team Files");
        assert_eq!(request.tool_name.as_deref(), Some("ask_form"));
        assert_eq!(request.conversation_id, Some(conversation));
        assert_eq!(request.message, "Which workspace?");
        manager
            .elicitations()
            .respond(request.id, response)
            .unwrap();
        let out = output(running).await;
        assert_eq!(
            serde_json::from_str::<Value>(&out.content).unwrap(),
            expected
        );
    }
    manager.shutdown().await;
}

#[tokio::test]
async fn forms_asking_for_secrets_never_reach_the_user() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    let updates = manager.elicitations().subscribe();
    let mut refused = manager.elicitations().refused_forms();
    let out = output(call(&manager, ConversationId::new(), "ask_secret")).await;
    assert!(out.content.contains("-32602"), "{}", out.content);
    assert!(!updates.has_changed().unwrap(), "nothing may be shown");
    let form = refused.try_recv().expect("the user is told");
    assert_eq!(form.server_name, "Team Files");
    manager.shutdown().await;
}

#[tokio::test]
async fn links_are_shown_in_full_and_accepted_without_content() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    let running = call(&manager, ConversationId::new(), "ask_url");
    let request = next_request(&manager).await;
    assert_eq!(
        request.kind,
        ElicitationKind::Url {
            url: "https://example.com/connect".into(),
            host: "example.com".into(),
            warnings: Vec::new(),
        }
    );
    manager
        .elicitations()
        .respond(request.id, ElicitationResponse::accept_empty())
        .unwrap();
    assert_eq!(output(running).await.content, r#"{"action":"accept"}"#);
    manager.shutdown().await;
}

#[tokio::test]
async fn requests_disappear_when_the_server_or_the_call_is_cancelled() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;

    // Withdrawn by the server right after it asked.
    let running = call(&manager, ConversationId::new(), "ask_and_cancel");
    assert!(eventually(WAIT, || fx.log_contains("tools/call ask_and_cancel")).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(manager.elicitations().pending().is_empty());
    running.abort();

    // Withdrawn because the user stopped the tool call.
    let running = call(&manager, ConversationId::new(), "ask_form");
    next_request(&manager).await;
    running.abort();
    assert!(eventually(WAIT, || manager.elicitations().pending().is_empty()).await);
    manager.shutdown().await;
}

#[tokio::test]
async fn waiting_for_the_user_does_not_time_the_call_out() {
    let fx = StdioFixture::new();
    let mut config = fx.config("files", &["--elicit"]);
    config.tool_timeout_secs = Some(1);
    let manager = connected(config).await;
    let running = call(&manager, ConversationId::new(), "ask_form");
    let request = next_request(&manager).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    manager
        .elicitations()
        .respond(request.id, workspace("late"))
        .unwrap();
    let out = output(running).await;
    assert!(!out.is_error && out.content.contains("late"), "{out:?}");
    manager.shutdown().await;
}

#[tokio::test]
async fn input_required_results_are_retried_with_answers_and_state() {
    let fx = StdioFixture::new();
    let manager = modern_stdio_manager(&fx).await;
    assert!(fx.log_contains(r#"capabilities {"elicitation":{"form":{},"url":{}}}"#));
    let running = call(&manager, ConversationId::new(), "ask_input_required");
    let request = next_request(&manager).await;
    assert_eq!(request.tool_name.as_deref(), Some("ask_input_required"));
    manager
        .elicitations()
        .respond(request.id, workspace("design"))
        .unwrap();
    let out = output(running).await;
    assert_eq!(
        serde_json::from_str::<Value>(&out.content).unwrap(),
        json!({
            "answers": {"ws": {"action": "accept", "content": {"workspace": "design"}}},
            "state": "opaque+/=",
            "arguments": {"path": "a.txt"}
        })
    );
    assert_eq!(fx.tool_call_count(), 2);
    manager.shutdown().await;
}

#[tokio::test]
async fn turning_a_server_off_removes_its_question_and_ends_the_call() {
    let fx = StdioFixture::new();
    // No request is in flight while this question is open.
    let manager = modern_stdio_manager(&fx).await;
    let running = call(&manager, ConversationId::new(), "ask_input_required");
    next_request(&manager).await;
    manager.set_enabled("files", false).await.unwrap();
    assert!(manager.elicitations().pending().is_empty());
    let out = output(running).await;
    assert!(
        out.is_error && out.content.contains("disconnected"),
        "{out:?}"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn a_server_can_have_three_questions_open() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    let running = call(&manager, ConversationId::new(), "ask_four");
    // The fourth is refused at once, and with it the mock ends the call.
    let out = output(running).await;
    assert!(out.content.contains("too many open questions"), "{out:?}");
    assert!(eventually(WAIT, || fx.log_contains("response question-4 error -32600")).await);
    manager.shutdown().await;
}

#[tokio::test]
async fn required_pages_are_opened_then_the_call_is_retried() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    let running = call(&manager, ConversationId::new(), "ask_page_error");
    let request = next_request(&manager).await;
    assert!(matches!(request.kind, ElicitationKind::Url { .. }));
    manager
        .elicitations()
        .respond(request.id, ElicitationResponse::accept_empty())
        .unwrap();
    // The retry waits until the user says that the page is done.
    let follow_up = next_request(&manager).await;
    assert!(matches!(
        follow_up.kind,
        ElicitationKind::UrlFollowUp { .. }
    ));
    assert_eq!(fx.tool_call_count(), 1);
    manager
        .elicitations()
        .respond(follow_up.id, ElicitationResponse::accept_empty())
        .unwrap();
    assert_eq!(output(running).await.content, "connected");
    manager.shutdown().await;
}

#[tokio::test]
async fn declining_a_required_page_stops_the_call() {
    let fx = StdioFixture::new();
    let manager = stdio_manager(&fx).await;
    let running = call(&manager, ConversationId::new(), "ask_page_error");
    let request = next_request(&manager).await;
    manager
        .elicitations()
        .respond(request.id, ElicitationResponse::Decline)
        .unwrap();
    let out = output(running).await;
    assert!(out.is_error && out.content.contains("Authorization is required"));
    assert_eq!(fx.tool_call_count(), 1);
    manager.shutdown().await;
}

fn sse(body: Body) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(body)
        .unwrap()
}

/// Streamable HTTP server whose tool asks a question on the response stream of
/// the call and finishes that stream once the answer arrives as its own POST.
/// With `on_server_stream` the question comes on the `GET` stream instead, and
/// is delivered twice, as after a resumed connection.
async fn spawn_http_server(on_server_stream: bool) -> (String, JoinHandle<()>) {
    let answered = Arc::new(Notify::new());
    let asked = Arc::new(Notify::new());
    let accepted = Arc::new(AtomicBool::new(false));
    let handler = move |method: Method, body: Bytes| {
        let (answered, accepted) = (Arc::clone(&answered), Arc::clone(&accepted));
        let asked = Arc::clone(&asked);
        async move {
            let question = json!({
                "jsonrpc": "2.0", "id": "q1", "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "message": "Delete 14 files?",
                    "requestedSchema": {"type": "object", "properties": {}}
                }
            });
            if method == Method::GET {
                let events = futures::stream::unfold(0, move |step| {
                    let (asked, question) = (Arc::clone(&asked), question.clone());
                    async move {
                        match step {
                            0 => asked.notified().await,
                            1 => {}
                            _ => std::future::pending().await,
                        }
                        let chunk = format!("data: {question}\n\n");
                        Some((Ok::<_, std::convert::Infallible>(chunk), step + 1))
                    }
                });
                return sse(Body::from_stream(events));
            }
            if method != Method::POST {
                return StatusCode::ACCEPTED.into_response();
            }
            let message: Value = serde_json::from_slice(&body).unwrap();
            let id = message["id"].clone();
            let reply = |result: Value| {
                let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                ([(header::CONTENT_TYPE, "application/json")], body).into_response()
            };
            match message["method"].as_str() {
                Some("initialize") => reply(json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {"tools": {"listChanged": on_server_stream}},
                    "serverInfo": {"name": "asker", "version": "1"}
                })),
                Some("tools/list") => reply(json!({
                    "tools": [{"name": "ask", "inputSchema": {"type": "object"}}]
                })),
                Some("tools/call") => {
                    let events = futures::stream::unfold(0, move |step| {
                        let (answered, accepted) = (Arc::clone(&answered), Arc::clone(&accepted));
                        let (question, id) = (question.clone(), id.clone());
                        let asked = Arc::clone(&asked);
                        async move {
                            let event = match step {
                                0 if on_server_stream => {
                                    asked.notify_one();
                                    json!({
                                        "jsonrpc": "2.0", "method": "notifications/message",
                                        "params": {"level": "info", "data": "working"}
                                    })
                                }
                                0 => question,
                                1 => {
                                    answered.notified().await;
                                    let text = accepted.load(Ordering::SeqCst).to_string();
                                    json!({"jsonrpc": "2.0", "id": id, "result": {
                                        "content": [{"type": "text", "text": text}]
                                    }})
                                }
                                _ => return None,
                            };
                            let chunk = format!("data: {event}\n\n");
                            Some((Ok::<_, std::convert::Infallible>(chunk), step + 1))
                        }
                    });
                    sse(Body::from_stream(events))
                }
                Some(_) => StatusCode::ACCEPTED.into_response(),
                None => {
                    assert_eq!(id, json!("q1"));
                    accepted.store(message["result"]["action"] == "accept", Ordering::SeqCst);
                    answered.notify_one();
                    StatusCode::ACCEPTED.into_response()
                }
            }
        }
    };
    let app = axum::Router::new().route("/mcp", any(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (url, task)
}

#[tokio::test]
async fn http_servers_can_ask_during_a_streamed_call() {
    for on_server_stream in [false, true] {
        let (url, server) = spawn_http_server(on_server_stream).await;
        let manager = connected(http_config("files", &url, BTreeMap::new())).await;
        let running = call(&manager, ConversationId::new(), "ask");
        let request = next_request(&manager).await;
        assert_eq!(request.message, "Delete 14 files?");
        assert_eq!(request.tool_name.as_deref(), Some("ask"));
        // A second copy must neither be shown nor end the first one.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(manager.elicitations().pending().len(), 1);
        manager
            .elicitations()
            .respond(request.id, ElicitationResponse::accept_empty())
            .unwrap();
        assert_eq!(output(running).await.content, "true");
        manager.shutdown().await;
        server.abort();
    }
}

/// A modern HTTP server answers the call with a question and gets the answer
/// with a second call. Every request must declare the client's capabilities.
#[tokio::test]
async fn modern_http_servers_ask_through_the_result_of_the_call() {
    let handler = |method: Method, body: Bytes| async move {
        if method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        let message: Value = serde_json::from_slice(&body).unwrap();
        let params = &message["params"];
        let Some(id) = message.get("id") else {
            return StatusCode::ACCEPTED.into_response();
        };
        assert_eq!(
            params["_meta"]["io.modelcontextprotocol/clientCapabilities"],
            json!({"elicitation": {"form": {}, "url": {}}}),
            "{message}"
        );
        let result = match message["method"].as_str() {
            Some("server/discover") => json!({
                "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}}
            }),
            Some("tools/list") => json!({
                "tools": [{"name": "ask", "inputSchema": {"type": "object"}}]
            }),
            _ if params["inputResponses"].is_object() => json!({
                "content": [{"type": "text", "text": params["inputResponses"].to_string()}]
            }),
            _ => json!({
                "resultType": "input_required",
                "inputRequests": {"sure": {"method": "elicitation/create", "params": {
                    "message": "Delete 14 files?",
                    "requestedSchema": {"type": "object", "properties": {}}
                }}}
            }),
        };
        let body = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    };
    let app = axum::Router::new().route("/mcp", any(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let manager = connected(http_config("files", &url, BTreeMap::new())).await;
    let running = call(&manager, ConversationId::new(), "ask");
    let request = next_request(&manager).await;
    manager
        .elicitations()
        .respond(request.id, ElicitationResponse::Decline)
        .unwrap();
    assert_eq!(
        output(running).await.content,
        r#"{"sure":{"action":"decline"}}"#
    );
    manager.shutdown().await;
    server.abort();
}
