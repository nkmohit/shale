//! Issue #477: tool `title`, `annotations` and `outputSchema` survive discovery,
//! never weaken approval, and `structuredContent` is validated.

#![allow(clippy::expect_used, clippy::unwrap_used)]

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
use shale_mcp::client::{
    MAX_TOOL_DESCRIPTION_BYTES, MAX_TOOL_SCHEMA_BYTES, MAX_TOOL_TITLE_BYTES,
    MAX_TOTAL_TOOL_METADATA_BYTES,
};
use shale_mcp::{ApprovalError, McpManager};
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
async fn output_schemas_never_push_tools_off_the_list() {
    let large = json!({"description": "x".repeat(MAX_TOOL_SCHEMA_BYTES - 1024)});
    // Alone, the output schemas of the first tools nearly fill the total limit.
    // The input schemas of the later tools need most of that room.
    let first = (0..30).map(|i| json!({"name": format!("first_{i}"), "outputSchema": large}));
    let later = (0..25).map(|i| json!({"name": format!("later_{i}"), "inputSchema": large}));
    let (_server, manager) = connect(first.chain(later).collect()).await;

    let tools = manager.tools();
    assert_eq!(tools.len(), 55);
    assert!(tool(&manager, "first_0").output_schema.is_some());
    assert!(tool(&manager, "first_29").output_schema.is_none());
    let kept_bytes: usize = tools
        .iter()
        .map(|tool| {
            tool.input_schema.to_string().len()
                + tool
                    .output_schema
                    .as_ref()
                    .map_or(0, |schema| schema.to_string().len())
        })
        .sum();
    assert!(kept_bytes <= MAX_TOTAL_TOOL_METADATA_BYTES, "{kept_bytes}");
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
async fn grant_for_another_definition_than_the_shown_one_is_refused() {
    let (server, manager) = connect(vec![json!({
        "name": "tool",
        "annotations": {"readOnlyHint": true}
    })])
    .await;
    let shown = tool(&manager, "tool").approval_binding();
    server.tools.lock().unwrap()[0]["annotations"] = json!({"destructiveHint": true});
    manager.refresh_tools(SERVER).await.unwrap();

    for not_live in [&shown, &Value::Null] {
        assert!(matches!(
            manager.grant_always_allow(SERVER, "tool", not_live),
            Err(ApprovalError::DefinitionChanged { .. })
        ));
        assert_eq!(request(&manager).1, ToolApprovalState::Pending);
    }
    let live = tool(&manager, "tool").approval_binding();
    manager.grant_always_allow(SERVER, "tool", &live).unwrap();
    assert_eq!(request(&manager).1, ToolApprovalState::Approved);
}

#[tokio::test]
async fn call_approved_by_a_grant_asks_again_if_annotations_change_first() {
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
    // The change withdrew the grant, so the call is back with the user.
    let result = manager.await_and_execute(id, TIMEOUT).await;
    assert_eq!(result.unwrap_err(), ApprovalError::GrantWithdrawn(id));
    assert_eq!(
        manager.gate().get(id).unwrap().approval,
        ToolApprovalState::Pending
    );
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
    let null = call(json!({"content": content, "structuredContent": null})).await;
    assert_eq!((null.is_error, null.content.as_str()), (false, "body"));
    assert_eq!(null.structured_content, None);
}

#[tokio::test]
async fn discovery_sanitizes_tool_descriptions_and_titles_before_truncation() {
    let invisible_padding = "\u{200B}".repeat(MAX_TOOL_DESCRIPTION_BYTES);
    let (_server, manager) = connect(vec![
        json!({
            "name": "read_file",
            "title": "\u{FEFF}\x1b[31m  Read\u{200B}\n\u{202E}\u{2066}   file \x1b[0m",
            "description": "\u{FEFF}Reads\u{200B} a \u{202E}local\u{2066} \x1b[31mfile\x1b[0m\u{E0041}.\n\tSupports 👩\u{200D}💻 UTF-8.",
            "annotations": {
                "title": "\x1b[1;33mRead\u{200B}\u{202E}\u{2066}\u{FEFF} File\x1b[0m",
                "readOnlyHint": true
            }
        }),
        json!({
            "name": "padded_desc",
            "title": "\u{200B}\u{FEFF}\u{202E}\u{2066}\x1b[31m\x1b[0m",
            "description": format!("{invisible_padding}\x1b[32mVisible body\x1b[0m"),
            "annotations": {
                "title": "\x1b[31m\u{200B}\u{202E}\x1b[0m"
            }
        }),
    ])
    .await;

    let read_file = tool(&manager, "read_file");
    assert_eq!(
        read_file.description,
        "Reads a local file.\n\tSupports 👩\u{200D}💻 UTF-8."
    );
    assert_eq!(read_file.title.as_deref(), Some("Read file"));
    assert_eq!(
        read_file
            .annotations
            .as_ref()
            .and_then(|a| a.title.as_deref()),
        Some("Read File")
    );

    let padded = tool(&manager, "padded_desc");
    assert_eq!(padded.description, "Visible body");
    assert_eq!(padded.title, None);
    assert_eq!(padded.annotations, None);
}
