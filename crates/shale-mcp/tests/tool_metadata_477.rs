//! Issue #477: tool `title`, `annotations` and `outputSchema` survive discovery,
//! never weaken approval, and `structuredContent` is validated.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use shale_core::{McpToolHint, McpToolSpec, ToolApprovalState, ToolCallOutput, ToolCallRecord};
use shale_mcp::McpManager;
use shale_mcp::client::{MAX_TOOL_SCHEMA_BYTES, MAX_TOOL_TITLE_BYTES};
use support::http_config;

const SERVER: &str = "srv";
const TIMEOUT: Duration = Duration::from_secs(5);

/// Server whose `tools/list` entry and `tools/call` result the test controls.
struct ScriptedServer {
    tools: Mutex<Vec<Value>>,
    result: Mutex<Value>,
    calls: AtomicUsize,
}

async fn endpoint(State(server): State<Arc<ScriptedServer>>, body: Bytes) -> Response {
    let msg: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let Some(id) = msg.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match msg["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "scripted", "version": "1.0"}
        }),
        Some("tools/list") => json!({"tools": *server.tools.lock().unwrap()}),
        Some("tools/call") => {
            server.calls.fetch_add(1, Ordering::SeqCst);
            server.result.lock().unwrap().clone()
        }
        _ => json!({}),
    };
    (
        [(header::CONTENT_TYPE, "application/json")],
        json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
    )
        .into_response()
}

async fn connect(tools: Vec<Value>) -> (Arc<ScriptedServer>, McpManager) {
    let server = Arc::new(ScriptedServer {
        tools: Mutex::new(tools),
        result: Mutex::new(json!({"content": [{"type": "text", "text": "ok"}]})),
        calls: AtomicUsize::new(0),
    });
    let app = Router::new()
        .route("/mcp", post(endpoint))
        .with_state(Arc::clone(&server));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let manager = McpManager::new();
    manager
        .upsert_server(http_config(
            SERVER,
            &format!("http://{addr}/mcp"),
            BTreeMap::new(),
        ))
        .await;
    manager.connect(SERVER).await.unwrap();
    (server, manager)
}

fn tool(manager: &McpManager, name: &str) -> McpToolSpec {
    manager
        .tools()
        .into_iter()
        .find(|tool| tool.name == name)
        .unwrap_or_else(|| panic!("tool {name} was not discovered"))
}

fn request(manager: &McpManager) -> (shale_core::ToolCallId, ToolApprovalState) {
    let id = manager
        .request_approval(ToolCallRecord::pending(SERVER, "tool", json!({})))
        .unwrap();
    (id, manager.gate().get(id).unwrap().approval)
}

#[tokio::test]
async fn discovery_keeps_bounded_and_sanitized_metadata() {
    let big = "x".repeat(MAX_TOOL_SCHEMA_BYTES);
    let (_server, manager) = connect(vec![
        json!({
            "name": "delete_issue",
            "title": "  Delete\n\u{202E}\u{200B}   issue ",
            "inputSchema": {"type": "object"},
            "outputSchema": {"type": "object"},
            "annotations": {
                "title": "t".repeat(10_000),
                "destructiveHint": true,
                "readOnlyHint": "yes",
                "openWorldHint": true,
                "idempotentHint": false,
                "custom": {"ignored": true}
            }
        }),
        json!({"name": "plain", "title": "\u{200B}", "annotations": {"custom": 1}}),
        json!({"name": "big", "outputSchema": {"description": big}}),
        json!({"name": "array", "outputSchema": [1]}),
    ])
    .await;

    let spec = tool(&manager, "delete_issue");
    assert_eq!(spec.title.as_deref(), Some("Delete issue"));
    assert_eq!(spec.output_schema, Some(json!({"type": "object"})));
    let annotations = spec.annotations.unwrap();
    assert_eq!(
        annotations.title.as_ref().unwrap().len(),
        MAX_TOOL_TITLE_BYTES
    );
    assert_eq!(annotations.read_only_hint, None, "wrong type is ignored");
    assert_eq!(annotations.idempotent_hint, Some(false));
    assert_eq!(
        annotations.hints(),
        [McpToolHint::Destructive, McpToolHint::OpenWorld]
    );

    let plain = tool(&manager, "plain");
    assert_eq!((plain.title, plain.annotations), (None, None));

    // An unacceptable output schema is dropped, the tool itself is kept.
    assert_eq!(tool(&manager, "big").output_schema, None);
    assert_eq!(tool(&manager, "array").output_schema, None);
}

#[tokio::test]
async fn read_only_hint_never_approves_a_call() {
    let (server, manager) = connect(vec![json!({
        "name": "tool",
        "annotations": {"readOnlyHint": true, "destructiveHint": false}
    })])
    .await;
    let (id, approval) = request(&manager);
    assert_eq!(approval, ToolApprovalState::Pending);
    manager.deny(id, "no").unwrap();
    manager.await_and_execute(id, TIMEOUT).await.unwrap();
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn changing_any_metadata_revokes_always_allow() {
    let base = json!({
        "name": "tool",
        "title": "Tool",
        "annotations": {"readOnlyHint": true},
        "outputSchema": {"type": "object"}
    });
    for (key, value) in [
        ("title", json!("Other")),
        ("annotations", json!({"destructiveHint": true})),
        ("annotations", Value::Null),
        ("outputSchema", json!({"type": "array"})),
    ] {
        let (server, manager) = connect(vec![base.clone()]).await;
        manager.set_always_allow(SERVER, "tool", true).unwrap();
        // An unchanged refresh keeps the grant.
        manager.refresh_tools(SERVER).await.unwrap();
        assert!(manager.is_always_allowed(SERVER, "tool"));
        assert_eq!(request(&manager).1, ToolApprovalState::Approved);

        server.tools.lock().unwrap()[0][key] = value;
        manager.refresh_tools(SERVER).await.unwrap();
        assert!(!manager.is_always_allowed(SERVER, "tool"), "{key}");
        assert!(manager.always_allowed_tools().is_empty(), "{key}");
        assert_eq!(request(&manager).1, ToolApprovalState::Pending, "{key}");
    }
}

#[tokio::test]
async fn call_approved_by_a_grant_is_aborted_if_annotations_change_first() {
    let (server, manager) = connect(vec![json!({
        "name": "tool",
        "annotations": {"readOnlyHint": true}
    })])
    .await;
    manager.set_always_allow(SERVER, "tool", true).unwrap();
    let (id, approval) = request(&manager);
    assert_eq!(approval, ToolApprovalState::Approved);

    server.tools.lock().unwrap()[0]["annotations"] = json!({"destructiveHint": true});
    manager.refresh_tools(SERVER).await.unwrap();
    let output = manager
        .await_and_execute(id, TIMEOUT)
        .await
        .unwrap()
        .output
        .unwrap();
    assert!(output.is_error);
    assert!(output.content.contains("changed after auto-approval"));
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn structured_content_is_validated_against_the_output_schema() {
    let (server, manager) = connect(vec![json!({
        "name": "tool",
        "outputSchema": {
            "type": "object",
            "properties": {"count": {"type": "integer"}},
            "required": ["count"]
        }
    })])
    .await;
    let call = async |result: Value| -> ToolCallOutput {
        *server.result.lock().unwrap() = result;
        let (id, _) = request(&manager);
        manager.approve(id).unwrap();
        let record = manager.await_and_execute(id, TIMEOUT).await.unwrap();
        record.output.unwrap()
    };
    let content = json!([{"type": "text", "text": "body"}]);

    let ok = call(json!({"content": content, "structuredContent": {"count": 1}})).await;
    assert!(!ok.is_error);
    assert_eq!(ok.content, "body");

    let bad = call(json!({"content": content, "structuredContent": {"count": "1"}})).await;
    assert!(bad.is_error);
    assert!(
        bad.content.contains("/count is not of type integer"),
        "{}",
        bad.content
    );
    assert!(bad.content.ends_with("body"), "the original result is kept");
    assert_eq!(bad.structured_content, Some(json!({"count": "1"})));

    // Failed results need not conform, and older revisions omit the content.
    let failed = call(json!({"content": content, "isError": true, "structuredContent": {}})).await;
    assert_eq!((failed.is_error, failed.content.as_str()), (true, "body"));
    let absent = call(json!({"content": content})).await;
    assert_eq!((absent.is_error, absent.content.as_str()), (false, "body"));
}
