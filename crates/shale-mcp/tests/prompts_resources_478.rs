//! Issue #478: discovery, refresh, and use of MCP prompts and resources.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use shale_core::{McpCatalog, McpCompletionRef};
use shale_mcp::client::MAX_CATALOG_ENTRIES;
use shale_mcp::{
    ClientOptions, McpClient, McpError, McpPromptContent, McpPromptRole, McpResourceBody,
    McpResult, TRANSPORT_EVENT_QUEUE_CAP, Transport, TransportEventSender, transport_event_channel,
};
use support::eventually;

type Handler = Box<dyn Fn(&str, &Value) -> McpResult<Value> + Send + Sync>;

struct MockTransport {
    version: &'static str,
    capabilities: Value,
    handler: Handler,
    calls: Mutex<Vec<(String, Value)>>,
}

impl MockTransport {
    fn calls_to(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, params)| params.clone())
            .collect()
    }
}

#[async_trait]
impl Transport for MockTransport {
    async fn request(&self, _id: u64, method: &str, params: Option<Value>) -> McpResult<Value> {
        let params = params.unwrap_or(Value::Null);
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), params.clone()));
        if method == "initialize" {
            return Ok(json!({
                "protocolVersion": self.version,
                "capabilities": self.capabilities,
                "serverInfo": {"name": "mock"}
            }));
        }
        (self.handler)(method, &params)
    }

    async fn notify(&self, _method: &str, _params: Option<Value>) -> McpResult<()> {
        Ok(())
    }

    async fn shutdown(&self) {}
}

fn method_not_found() -> McpError {
    McpError::Rpc {
        code: -32601,
        message: "Method not found".into(),
    }
}

async fn connect(
    version: &'static str,
    capabilities: Value,
    handler: impl Fn(&str, &Value) -> McpResult<Value> + Send + Sync + 'static,
) -> (Arc<McpClient>, Arc<MockTransport>, TransportEventSender) {
    let transport = Arc::new(MockTransport {
        version,
        capabilities,
        handler: Box::new(handler),
        calls: Mutex::new(Vec::new()),
    });
    let (tx, rx) = transport_event_channel(TRANSPORT_EVENT_QUEUE_CAP);
    let options = ClientOptions {
        list_changed_debounce: Duration::from_millis(40),
        ..ClientOptions::default()
    };
    let client = McpClient::from_transport("srv".into(), transport.clone(), rx, options)
        .await
        .expect("connect");
    (client, transport, tx)
}

async fn wait_for(client: &McpClient, ready: impl Fn(&McpCatalog) -> bool) -> McpCatalog {
    assert!(
        eventually(Duration::from_secs(5), || ready(&client.catalog())).await,
        "catalog never became ready: {:?}",
        client.catalog()
    );
    client.catalog()
}

#[tokio::test]
async fn lists_follow_pagination_and_skip_invalid_entries() {
    let (client, transport, _tx) = connect(
        "2025-06-18",
        json!({"prompts": {}, "resources": {}, "completions": {}}),
        |method, params| {
            let second_page = params.get("cursor").is_some();
            Ok(match (method, second_page) {
                ("prompts/list", false) => json!({
                    "prompts": [
                        {
                            "name": "review",
                            "title": "Review\u{202e}\ncode",
                            "description": "d".repeat(100_000),
                            "arguments": [{"name": "lang", "required": true}, {"name": "style"}]
                        },
                        {"name": "review"},
                        {"name": "bad\nname"},
                        {"name": "bad-arg", "arguments": [{"name": ""}]},
                        {"description": "no name"}
                    ],
                    "nextCursor": "p2"
                }),
                // A repeated cursor must not loop.
                ("prompts/list", true) => {
                    json!({"prompts": [{"name": "second"}], "nextCursor": "p2"})
                }
                ("resources/list", _) => json!({"resources": [
                    {"uri": "docs://a.md", "name": "A", "mimeType": "text/markdown"},
                    {"uri": "x".repeat(5_000), "name": "too long"}
                ]}),
                ("resources/templates/list", _) => json!({"resourceTemplates": [
                    {"uriTemplate": "db://{table}", "name": "Table"},
                    {"uriTemplate": "db://{broken", "name": "Broken"}
                ]}),
                _ => return Err(method_not_found()),
            })
        },
    )
    .await;

    let catalog = wait_for(&client, |c| {
        !c.prompts.is_empty() && !c.resources.is_empty() && !c.resource_templates.is_empty()
    })
    .await;

    let names: Vec<&str> = catalog.prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["review", "second"]);
    let review = &catalog.prompts[0];
    assert_eq!(review.server_id, "srv");
    assert_eq!(review.title.as_deref(), Some("Review code"));
    assert!(review.description.len() <= 1024);
    assert_eq!(review.arguments.len(), 2);
    assert!(review.arguments[0].required && !review.arguments[1].required);
    assert_eq!(catalog.resources.len(), 1);
    assert_eq!(catalog.resources[0].uri, "docs://a.md");
    assert_eq!(catalog.resource_templates.len(), 1);
    assert_eq!(catalog.completion_server_ids, ["srv"]);
    assert_eq!(transport.calls_to("prompts/list").len(), 2);
    assert!(transport.calls_to("tools/list").is_empty());
}

#[tokio::test]
async fn lists_are_capped_per_server() {
    let (client, _transport, _tx) = connect("2025-03-26", json!({"prompts": {}}), |_, params| {
        let page: usize = params
            .get("cursor")
            .and_then(Value::as_str)
            .map_or(0, |c| c.parse().unwrap());
        let prompts: Vec<Value> = (0..200)
            .map(|i| json!({"name": format!("p{page}-{i}")}))
            .collect();
        Ok(json!({"prompts": prompts, "nextCursor": (page + 1).to_string()}))
    })
    .await;
    let catalog = wait_for(&client, |c| !c.prompts.is_empty()).await;
    assert_eq!(catalog.prompts.len(), MAX_CATALOG_ENTRIES);
}

#[tokio::test]
async fn unadvertised_or_failing_lists_do_not_affect_the_connection() {
    let (client, transport, tx) =
        connect(
            "2025-03-26",
            json!({"tools": {}}),
            |method, _| match method {
                "tools/list" => Ok(json!({"tools": [{"name": "t"}]})),
                _ => Err(method_not_found()),
            },
        )
        .await;
    // A server that never advertised prompts cannot make Shale poll for them.
    tx.send_notification("notifications/prompts/list_changed".into(), None);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(transport.calls_to("prompts/list").is_empty());
    assert_eq!(client.catalog(), McpCatalog::default());

    let (client, transport, _tx) = connect(
        "2025-03-26",
        json!({"tools": {}, "prompts": {}, "resources": {}}),
        |method, _| match method {
            "tools/list" => Ok(json!({"tools": [{"name": "t"}]})),
            "resources/list" => Ok(json!({"resources": [{"uri": "a://b", "name": "b"}]})),
            // Both `prompts/list` and the optional templates list are missing.
            _ => Err(method_not_found()),
        },
    )
    .await;
    wait_for(&client, |c| c.resources.len() == 1).await;
    assert!(client.has_tool("t"));
    assert_eq!(client.closed_reason(), None);
    assert_eq!(transport.calls_to("prompts/list").len(), 1);
    // The missing prompts are reported. Templates are optional, so they are not.
    let catalog = wait_for(&client, |c| !c.list_failures.is_empty()).await;
    assert_eq!(catalog.list_failures.len(), 1);
    assert_eq!(catalog.list_failures[0].server_id, "srv");
    assert_eq!(catalog.list_failures[0].list, "prompts");
    assert!(
        catalog.list_failures[0].error.contains("Method not found"),
        "{:?}",
        catalog.list_failures
    );
}

#[tokio::test]
async fn failed_refresh_is_reported_until_the_list_loads_again() {
    let broken = Arc::new(Mutex::new(false));
    let is_broken = Arc::clone(&broken);
    let (client, _transport, tx) = connect("2025-06-18", json!({"prompts": {}}), move |_, _| {
        if *is_broken.lock().unwrap() {
            return Err(method_not_found());
        }
        Ok(json!({"prompts": [{"name": "review"}]}))
    })
    .await;
    wait_for(&client, |c| c.prompts.len() == 1).await;

    *broken.lock().unwrap() = true;
    tx.send_notification("notifications/prompts/list_changed".into(), None);
    let catalog = wait_for(&client, |c| !c.list_failures.is_empty()).await;
    assert_eq!(catalog.prompts.len(), 1, "the last good list stays usable");

    *broken.lock().unwrap() = false;
    tx.send_notification("notifications/prompts/list_changed".into(), None);
    wait_for(&client, |c| c.list_failures.is_empty()).await;
}

#[tokio::test]
async fn dropped_parts_are_named_and_bounded() {
    let (client, _transport, _tx) = connect("2025-06-18", json!({"tools": {}}), |method, _| {
        Ok(match method {
            "prompts/get" => {
                let mut messages = vec![json!({"role": "user"})];
                messages.extend((0..66).map(
                    |i| json!({"role": "user", "content": {"type": "text", "text": i.to_string()}}),
                ));
                json!({ "messages": messages })
            }
            "resources/read" => {
                let contents: Vec<Value> = (0..30)
                    .map(|i| json!({"uri": format!("a://{i}\u{202e}"), "text": "x"}))
                    .collect();
                json!({ "contents": contents })
            }
            _ => json!({"tools": []}),
        })
    })
    .await;

    let prompt = client
        .get_prompt("p", &BTreeMap::new(), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(prompt.items.len(), 64);
    assert_eq!(
        prompt.dropped,
        [
            "Left out prompt message 1: it has no content",
            "Left out prompt message 66: only 64 messages are accepted",
            "Left out prompt message 67: only 64 messages are accepted",
        ]
    );

    let contents = client
        .read_resource("a://0", Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(contents.items.len(), 16);
    // 14 parts are over the limit: eight are named and six are counted.
    assert_eq!(contents.dropped.len(), 8);
    assert_eq!(
        contents.dropped[0],
        "Left out `a://16`: only 16 parts are accepted"
    );
    assert_eq!(contents.dropped_unnamed, 6);
}

#[tokio::test]
async fn list_changed_refreshes_only_the_matching_list_and_is_coalesced() {
    let revision = Arc::new(Mutex::new(1));
    let served = Arc::clone(&revision);
    let (client, transport, tx) = connect(
        "2025-03-26",
        json!({"prompts": {"listChanged": true}, "resources": {"listChanged": true}}),
        move |method, _| {
            let rev = *served.lock().unwrap();
            Ok(match method {
                "prompts/list" => json!({"prompts": [{"name": format!("p{rev}")}]}),
                "resources/list" => {
                    json!({"resources": [{"uri": format!("r://{rev}"), "name": "r"}]})
                }
                _ => json!({"resourceTemplates": []}),
            })
        },
    )
    .await;
    wait_for(&client, |c| {
        !c.prompts.is_empty() && !c.resources.is_empty()
    })
    .await;

    *revision.lock().unwrap() = 2;
    // Fill the ordinary queue first: `list_changed` must not be dropped with it.
    for _ in 0..500 {
        tx.send_notification("notifications/message".into(), None);
    }
    for _ in 0..1_000 {
        tx.send_notification("notifications/prompts/list_changed".into(), None);
    }
    let catalog = wait_for(&client, |c| c.prompts[0].name == "p2").await;
    assert_eq!(catalog.resources[0].uri, "r://1");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(transport.calls_to("resources/list").len(), 1);
    // The storm may straddle one debounce window, never more.
    assert!(transport.calls_to("prompts/list").len() <= 3);

    tx.send_notification("notifications/resources/list_changed".into(), None);
    wait_for(&client, |c| c.resources[0].uri == "r://2").await;
}

#[tokio::test]
async fn get_prompt_and_read_resource_parse_every_content_type() {
    let (client, transport, _tx) = connect(
        "2025-06-18",
        json!({"prompts": {}, "resources": {}}),
        |method, _| {
            Ok(match method {
                "prompts/get" => json!({"messages": [
                    {"role": "user", "content": {"type": "text", "text": "hi"}},
                    {"role": "assistant", "content": {"type": "image", "mimeType": "image/png", "data": "AAAA"}},
                    {"role": "user", "content": {"type": "resource", "resource": {"uri": "a://b", "text": "body"}}},
                    {"role": "user", "content": {"type": "resource_link", "uri": "a://c"}},
                    {"role": "user", "content": {"type": "audio", "data": "AAAA"}}
                ]}),
                "resources/read" => json!({"contents": [
                    {"uri": "a://b", "mimeType": "text/plain", "text": "body"},
                    {"uri": "a://c", "blob": "AAAA"},
                    {"uri": "a://neither"}
                ]}),
                _ => json!({"prompts": [], "resources": [], "resourceTemplates": []}),
            })
        },
    )
    .await;

    let arguments = BTreeMap::from([("lang".to_owned(), "rust".to_owned())]);
    let messages = client
        .get_prompt("review", &arguments, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(messages.dropped.is_empty());
    let messages = messages.items;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[1].role, McpPromptRole::Assistant);
    assert!(
        matches!(&messages[1].content, McpPromptContent::Image { mime_type, .. } if mime_type == "image/png")
    );
    assert!(matches!(&messages[2].content, McpPromptContent::Resource(r) if r.uri == "a://b"));
    assert!(
        matches!(&messages[3].content, McpPromptContent::ResourceLink { uri } if uri == "a://c")
    );
    assert!(matches!(&messages[4].content, McpPromptContent::Unsupported(k) if k == "audio"));
    assert_eq!(
        transport.calls_to("prompts/get"),
        [json!({"name": "review", "arguments": {"lang": "rust"}})]
    );

    let contents = client
        .read_resource("a://b", Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        contents.dropped,
        ["Left out `a://neither`: it has neither text nor data"]
    );
    let contents = contents.items;
    assert_eq!(contents.len(), 2);
    assert_eq!(contents[0].body, McpResourceBody::Text("body".into()));
    assert_eq!(contents[1].body, McpResourceBody::Blob("AAAA".into()));
}

#[tokio::test]
async fn completions_follow_capability_and_protocol_version() {
    let respond = |method: &str, _: &Value| {
        // Every new server is asked for its protocol era first.
        if method == "server/discover" {
            return Err(method_not_found());
        }
        assert_eq!(method, "completion/complete");
        Ok(json!({"completion": {"values": ["rust", "", "ruby\n", 7, "ruby"]}}))
    };
    let context = BTreeMap::from([("style".to_owned(), "short".to_owned())]);
    let prompt = McpCompletionRef::Prompt {
        name: "review".into(),
    };

    let (client, transport, _tx) = connect("2025-06-18", json!({"completions": {}}), respond).await;
    let values = client
        .complete_argument(&prompt, "lang", "ru", &context)
        .await
        .unwrap();
    assert_eq!(values, ["rust", "ruby"]);
    assert_eq!(
        transport.calls_to("completion/complete"),
        [json!({
            "ref": {"type": "ref/prompt", "name": "review"},
            "argument": {"name": "lang", "value": "ru"},
            "context": {"arguments": {"style": "short"}}
        })]
    );

    // `context` does not exist before 2025-06-18.
    let (client, transport, _tx) = connect("2025-03-26", json!({"completions": {}}), respond).await;
    let template = McpCompletionRef::ResourceTemplate {
        uri_template: "db://{table}".into(),
    };
    client
        .complete_argument(&template, "table", "", &context)
        .await
        .unwrap();
    assert_eq!(
        transport.calls_to("completion/complete"),
        [json!({
            "ref": {"type": "ref/resource", "uri": "db://{table}"},
            "argument": {"name": "table", "value": ""}
        })]
    );

    let (client, transport, _tx) = connect("2025-06-18", json!({}), respond).await;
    let values = client
        .complete_argument(&prompt, "lang", "ru", &context)
        .await
        .unwrap();
    assert!(values.is_empty());
    assert!(transport.calls_to("completion/complete").is_empty());
}

/// A server that was redeployed answers with `404` until a new session is started.
#[tokio::test]
async fn replaced_session_lists_prompts_again() {
    let expired = AtomicBool::new(false);
    let redeployed = AtomicBool::new(false);
    let (client, _transport, _events) = connect(
        "2025-06-18",
        json!({"prompts": {}}),
        move |method, _| match method {
            "prompts/list" if redeployed.load(Ordering::SeqCst) => {
                Ok(json!({"prompts": [{"name": "new"}]}))
            }
            "prompts/list" => Ok(json!({"prompts": [{"name": "old"}]})),
            "prompts/get" if !expired.swap(true, Ordering::SeqCst) => {
                redeployed.store(true, Ordering::SeqCst);
                Err(McpError::SessionExpired)
            }
            "prompts/get" => Ok(json!({"messages": []})),
            _ => Err(method_not_found()),
        },
    )
    .await;
    wait_for(&client, |c| c.prompts.iter().any(|p| p.name == "old")).await;

    client
        .get_prompt("old", &BTreeMap::new(), Duration::from_secs(5))
        .await
        .expect("answered in the new session");
    wait_for(&client, |c| c.prompts.iter().any(|p| p.name == "new")).await;
}

#[tokio::test]
async fn lists_that_always_end_the_session_are_not_repeated_without_end() {
    let (client, transport, _events) = connect(
        "2025-06-18",
        json!({"prompts": {}, "resources": {}}),
        |method, _| match method {
            "prompts/list" | "resources/list" | "resources/templates/list" => {
                Err(McpError::SessionExpired)
            }
            "prompts/get" => Ok(json!({"messages": []})),
            _ => Err(method_not_found()),
        },
    )
    .await;
    let lists = || {
        let calls = transport.calls.lock().unwrap();
        calls.iter().filter(|(m, _)| m.ends_with("/list")).count()
    };
    assert!(eventually(Duration::from_secs(5), || lists() >= 3).await);
    client
        .get_prompt("any", &BTreeMap::new(), Duration::from_secs(5))
        .await
        .expect("prompts/get works");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let settled = lists();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(lists(), settled);
}

/// Prompts that the old session listed are out of date if the session is replaced while
/// the resources are being listed.
#[tokio::test]
async fn list_from_a_session_replaced_meanwhile_is_fetched_again() {
    let redeployed = AtomicBool::new(false);
    let (client, _transport, _events) = connect(
        "2025-06-18",
        json!({"prompts": {}, "resources": {}}),
        move |method, _| match method {
            "prompts/list" if redeployed.load(Ordering::SeqCst) => {
                Ok(json!({"prompts": [{"name": "new"}]}))
            }
            "prompts/list" => Ok(json!({"prompts": [{"name": "old"}]})),
            "resources/list" if !redeployed.swap(true, Ordering::SeqCst) => {
                Err(McpError::SessionExpired)
            }
            "resources/list" => Ok(json!({"resources": []})),
            _ => Err(method_not_found()),
        },
    )
    .await;
    wait_for(&client, |c| c.prompts.iter().any(|p| p.name == "new")).await;
}

#[tokio::test]
async fn catalog_sanitizes_prompt_and_resource_descriptions_and_titles() {
    let (client, _transport, _events) = connect(
        "2025-06-18",
        json!({"prompts": {}, "resources": {}}),
        |method, _| {
            Ok(match method {
                "prompts/list" => json!({
                    "prompts": [
                        {
                            "name": "audit",
                            "title": "\u{FEFF}\x1b[31mAudit\u{200B}\u{202E}\u{2066} code\x1b[0m",
                            "description": "\u{200B}Check\u{FEFF} \u{202E}security\u{2066} \x1b[33mrules\x1b[0m",
                            "arguments": [{
                                "name": "target",
                                "description": "\u{200B}Target\u{202E} \x1b[31mpath\x1b[0m\u{FEFF}"
                            }]
                        },
                        {
                            "name": "blank_meta",
                            "title": "\u{200B}\u{FEFF}\u{202E}\x1b[31m\x1b[0m",
                            "description": "\u{200B}\u{2066}\x1b[0m"
                        }
                    ]
                }),
                "resources/list" => json!({
                    "resources": [{
                        "uri": "docs://guide.md",
                        "name": "\u{200B}\x1b[31mGuide\x1b[0m\u{202E}",
                        "title": "\u{FEFF}User\u{200B} \u{2066}Guide\x1b[0m",
                        "description": "\x1b[32mRead\u{200B} \u{202E}first\u{FEFF}\x1b[0m"
                    }]
                }),
                "resources/templates/list" => json!({
                    "resourceTemplates": [{
                        "uriTemplate": "db://{table}",
                        "name": "\u{200B}Table\u{202E}\x1b[31m\x1b[0m",
                        "title": "\u{FEFF}\x1b[36mDB\u{200B} \u{2066}Table\x1b[0m",
                        "description": "\u{200B}Query\u{202E} \x1b[31mrows\x1b[0m\u{FEFF}"
                    }]
                }),
                _ => json!({}),
            })
        },
    )
    .await;

    let catalog = wait_for(&client, |c| {
        c.prompts.len() == 2 && !c.resources.is_empty() && !c.resource_templates.is_empty()
    })
    .await;

    let audit = &catalog.prompts[0];
    assert_eq!(audit.title.as_deref(), Some("Audit code"));
    assert_eq!(audit.description, "Check security rules");
    assert_eq!(audit.arguments[0].description, "Target path");

    let blank = &catalog.prompts[1];
    assert_eq!(blank.title, None);
    assert_eq!(blank.description, "");

    let res = &catalog.resources[0];
    assert_eq!(res.name, "Guide");
    assert_eq!(res.title.as_deref(), Some("User Guide"));
    assert_eq!(res.description, "Read first");

    let tpl = &catalog.resource_templates[0];
    assert_eq!(tpl.name, "Table");
    assert_eq!(tpl.title.as_deref(), Some("DB Table"));
    assert_eq!(tpl.description, "Query rows");
}
