use super::*;

// ---------------------------------------------------------------------------
// 7. Issue #55: tools/list cursor loops, dedup, name validation & size caps
// ---------------------------------------------------------------------------

type ToolsListHandler = Box<dyn Fn(Option<&str>, usize) -> Value + Send + Sync>;

struct MockToolsTransport {
    list_calls: Arc<AtomicUsize>,
    handler: ToolsListHandler,
}

#[async_trait]
impl Transport for MockToolsTransport {
    async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-tools", "version": "1.0"}
            })),
            "tools/list" => {
                let call_idx = self.list_calls.fetch_add(1, Ordering::SeqCst);
                let cursor = params
                    .as_ref()
                    .and_then(|p| p.get("cursor"))
                    .and_then(Value::as_str);
                Ok((self.handler)(cursor, call_idx))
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
async fn client_breaks_duplicate_and_cyclic_tools_list_pagination_loops() {
    // 1. Self-repeating cursor ("same-cursor" -> "same-cursor"): must stop after 2 calls.
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(|_cursor, _idx| {
            json!({
                "tools": [{"name": "t1", "description": "tool 1"}],
                "nextCursor": "same-cursor"
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("loop".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(list_calls.load(Ordering::SeqCst), 2);
    assert_eq!(client.tools().len(), 1);
    assert_eq!(client.tools()[0].name, "t1");

    // 2. Multi-step cycle (None -> "c1" -> "c2" -> "c1"): must stop after 3 calls.
    let cycle_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&cycle_calls),
        handler: Box::new(|cursor, _idx| match cursor {
            None => json!({"tools": [{"name": "a"}], "nextCursor": "c1"}),
            Some("c1") => json!({"tools": [{"name": "b"}], "nextCursor": "c2"}),
            Some("c2") => json!({"tools": [{"name": "c"}], "nextCursor": "c1"}),
            _ => json!({"tools": []}),
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("cycle".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(cycle_calls.load(Ordering::SeqCst), 3);
    let names: Vec<String> = client.tools().into_iter().map(|t| t.name).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
}

#[tokio::test]
async fn client_deduplicates_validates_names_and_caps_tool_metadata() {
    let huge_desc = "é".repeat(MAX_TOOL_DESCRIPTION_BYTES); // > 2x cap, multi-byte UTF-8
    let huge_schema = json!({
        "type": "object",
        "properties": {
            "blob": {"type": "string", "description": "x".repeat(MAX_TOOL_SCHEMA_BYTES + 1024)}
        }
    });
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(move |cursor, _idx| match cursor {
            None => json!({
                "tools": [
                    {"name": "", "description": "empty"},
                    {"name": "   ", "description": "whitespace"},
                    {"name": "bad\nname", "description": "newline"},
                    {"name": "bad\0name", "description": "nul"},
                    {"name": "bad\x1bname", "description": "esc"},
                    {"name": "a".repeat(300), "description": "too long"},
                    {"name": "good_tool", "description": "first-wins"},
                    {"name": "good_tool", "description": "duplicate-same-page"},
                    {"name": "long_desc_tool", "description": huge_desc},
                    {"name": "huge_schema_tool", "description": "ok", "inputSchema": huge_schema}
                ],
                "nextCursor": "p2"
            }),
            Some("p2") => json!({
                "tools": [
                    {"name": "good_tool", "description": "duplicate-next-page"},
                    {"name": "second_tool", "description": "valid"}
                ]
            }),
            _ => json!({"tools": []}),
        }),
    });

    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("caps".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();

    let tools = client.tools();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["good_tool", "long_desc_tool", "second_tool"]);
    assert_eq!(tools[0].description, "first-wins");
    assert!(tools[1].description.len() <= MAX_TOOL_DESCRIPTION_BYTES);
    assert!(tools[1].description.contains("[truncated]"));
}

#[tokio::test]
async fn client_enforces_max_tools_and_aggregate_metadata_byte_cap() {
    // 1. More than MAX_TOOLS unique tools are capped at MAX_TOOLS.
    let list_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&list_calls),
        handler: Box::new(|_cursor, idx| {
            let tools: Vec<Value> = (0..150)
                .map(|i| json!({"name": format!("tool_{idx}_{i}"), "description": "ok"}))
                .collect();
            json!({
                "tools": tools,
                "nextCursor": format!("page-{}", idx + 1)
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("many".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    assert_eq!(client.tools().len(), MAX_TOOLS);

    // 2. Aggregate metadata bytes across tools stay within MAX_TOTAL_TOOL_METADATA_BYTES.
    let medium_schema = json!({
        "type": "object",
        "properties": {
            "p": {"type": "string", "description": "z".repeat(48 * 1024)}
        }
    });
    let agg_calls = Arc::new(AtomicUsize::new(0));
    let transport = Arc::new(MockToolsTransport {
        list_calls: Arc::clone(&agg_calls),
        handler: Box::new(move |_cursor, idx| {
            let tools: Vec<Value> = (0..20)
                .map(|i| {
                    json!({
                        "name": format!("heavy_{idx}_{i}"),
                        "description": "d".repeat(4096),
                        "inputSchema": medium_schema
                    })
                })
                .collect();
            json!({
                "tools": tools,
                "nextCursor": format!("h-{}", idx + 1)
            })
        }),
    });
    let (_tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let client = McpClient::from_transport("heavy".into(), transport, rx, ClientOptions::default())
        .await
        .unwrap();
    let tools = client.tools();
    assert!(!tools.is_empty());
    assert!(tools.len() < MAX_TOOLS);
    let total_bytes: usize = tools
        .iter()
        .map(|t| {
            t.name.len() + t.description.len() + serde_json::to_vec(&t.input_schema).unwrap().len()
        })
        .sum();
    assert!(
        total_bytes <= MAX_TOTAL_TOOL_METADATA_BYTES,
        "aggregate metadata {total_bytes} exceeded {MAX_TOTAL_TOOL_METADATA_BYTES}"
    );
}

// ---------------------------------------------------------------------------
// 8. Issue #55: Strict JSON-RPC frame classification
// ---------------------------------------------------------------------------

#[test]
fn jsonrpc_rejects_hybrid_method_response_and_malformed_error_objects() {
    let malformed = [
        // Hybrid request + result/error frames.
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","result":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping","error":{"code":-32600,"message":"bad"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/x","result":{}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/x","error":{"code":-32600,"message":"bad"}}"#,
        // Error object missing required `code` or `message` or wrong types.
        r#"{"jsonrpc":"2.0","id":1,"error":{}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"message":"missing code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":"-32600","message":"string code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":1.5,"message":"float code"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":123}}"#,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":null}}"#,
    ];
    for frame in malformed {
        let err = jsonrpc::parse_payload(frame.as_bytes())
            .expect_err(&format!("expected protocol rejection for {frame}"));
        assert!(
            matches!(err, McpError::Protocol(_)),
            "unexpected error for {frame}: {err:?}"
        );
    }

    // Valid error frame with integer code and string message still parses.
    let parsed = jsonrpc::parse_payload(
        br#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"invalid params"}}"#,
    )
    .expect("valid error frame must parse");
    assert_eq!(parsed.len(), 1);
}
