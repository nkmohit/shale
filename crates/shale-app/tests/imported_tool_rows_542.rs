//! End-to-end tests for Issue #542: tool rows of an imported chat reach the model, and
//! stay within the same limit as native tool outputs.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, ShaleEngine, ToolOutputBudget};
use shale_core::{
    AppCommand, CoreEvent, MessageStatus, ModelParams, ProviderConfig, ProviderKind, Role,
    SecretKey,
};
use shale_store::{ImportOptions, MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const FOLLOW_UP: &str = "What did the tools report?";

async fn recv_until<T>(
    what: &str,
    rx: &mut shale_app::CoreEventReceiver,
    mut pred: impl FnMut(CoreEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(value) = pred(rx.recv().await.expect("engine event channel closed")) {
                return value;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn read_http_body(socket: &mut TcpStream) -> Vec<u8> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let read = socket.read(&mut chunk).await.expect("read request");
        assert!(read > 0, "unexpected EOF reading HTTP request");
        request.extend_from_slice(&chunk[..read]);
        let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..header_end]).to_ascii_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while request.len() < body_start + length {
            let read = socket.read(&mut chunk).await.expect("read body");
            assert!(read > 0, "unexpected EOF reading HTTP body");
            request.extend_from_slice(&chunk[..read]);
        }
        return request[body_start..body_start + length].to_vec();
    }
}

/// Imports `rows` as JSONL, continues the chat with [`FOLLOW_UP`], and returns the
/// messages of the request that the provider receives.
async fn messages_sent_after_import(rows: &[Value], budget: ToolOutputBudget) -> Vec<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let (body_tx, mut body_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let body_tx = body_tx.clone();
            tokio::spawn(async move {
                let _ = body_tx.send(read_http_body(&mut socket).await);
                let sse = concat!(
                    "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Done.\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));
    let jsonl: String = rows.iter().map(|row| format!("{row}\n")).collect();
    let report = store
        .import_auto(jsonl.as_bytes(), ImportOptions::default())
        .expect("import JSONL");
    assert_eq!(report.messages_imported, rows.len() as u64);
    let conversation_id = store.list_conversations().expect("list")[0].id;
    let tree = store.load_tree(conversation_id).expect("load tree");
    let leaf = tree.conversation().active_leaf.expect("active leaf");

    let config = EngineConfig {
        auto_detect_local: false,
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
    .with_tool_output_budget(budget);
    let runtime = tokio::runtime::Handle::current();
    let (handle, mut rx) = ShaleEngine::spawn_on(&runtime, store.clone(), secrets, config);

    let mut provider = ProviderConfig::for_kind(ProviderKind::OpenAi);
    // With the default name, the engine would save this under the id of the built-in row.
    provider.display_name = "Mock OpenAI".to_owned();
    provider.base_url = format!("http://{addr}");
    provider.enabled = true;
    let provider_id = provider.id;
    let account = provider.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: provider })
        .expect("save provider");
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAi,
            account,
            api_key: SecretKey::new("sk-test-import"),
        })
        .expect("save api key");
    recv_until("the provider key", &mut rx, |event| match event {
        CoreEvent::ProvidersUpdated {
            configured_provider_ids,
            ..
        } => configured_provider_ids.contains(&provider_id).then_some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: Some(leaf),
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            content: FOLLOW_UP.to_owned(),
            attachments: vec![],
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send message");
    recv_until("the end of the reply", &mut rx, |event| match event {
        CoreEvent::StreamFinished {
            status: MessageStatus::Complete,
            ..
        } => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("stream error: {error}"),
        _ => None,
    })
    .await;

    // Only the request copy is shortened.
    let stored = store.load_tree(conversation_id).expect("reload tree");
    let stored_tool_rows: Vec<&str> = stored
        .active_path(leaf)
        .into_iter()
        .filter(|msg| msg.role == Role::Tool)
        .map(|msg| msg.content.as_str())
        .collect();
    let imported_tool_rows: Vec<&str> = rows
        .iter()
        .filter(|row| row["role"] == "tool")
        .filter_map(|row| row["content"].as_str())
        .collect();
    assert!(
        stored_tool_rows == imported_tool_rows,
        "stored rows changed"
    );

    // A background title request may arrive too. It has no assistant message.
    let messages = loop {
        let body = body_rx.recv().await.expect("captured request");
        let request: Value = serde_json::from_slice(&body).expect("JSON request body");
        let messages = request["messages"].as_array().expect("messages").clone();
        if messages.iter().any(|m| m["role"] == "assistant") {
            break messages;
        }
    };
    handle.shutdown();
    server.abort();
    messages
}

fn text_bytes(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter_map(|m| m["content"].as_str())
        .map(str::len)
        .sum()
}

/// Imports a chat of `turns` questions with one tool row each, and checks that its
/// request is larger than the one without tool rows, which is what was sent before
/// tool rows reached the model, by no more than the budget and one short notice.
async fn assert_import_stays_within_budget(turns: usize, tool_text: &str, window: u32) {
    let budget = ToolOutputBudget::for_context_window(Some(window));
    let with_tools: Vec<Value> = (0..turns)
        .flat_map(|turn| {
            [
                json!({"role": "user", "content": format!("Question {turn}")}),
                json!({"role": "tool", "content": format!("result {turn}: {tool_text}end")}),
                json!({"role": "assistant", "content": format!("Answer {turn}")}),
            ]
        })
        .collect();
    let without_tools: Vec<Value> = with_tools
        .iter()
        .filter(|row| row["role"] != "tool")
        .cloned()
        .collect();

    let (sent, before) = tokio::join!(
        messages_sent_after_import(&with_tools, budget),
        messages_sent_after_import(&without_tools, budget),
    );
    let newest = format!("result {}: ", turns - 1);
    assert!(
        sent.iter()
            .filter_map(|m| m["content"].as_str())
            .any(|text| text.contains(&newest)),
        "the newest tool result must reach the model"
    );
    let added = text_bytes(&sent) - text_bytes(&before);
    println!(
        "{turns} rows of {} bytes, {window}-token window: {} bytes before, {added} added, budget {}",
        tool_text.len(),
        text_bytes(&before),
        budget.total_bytes
    );
    assert!(added > budget.total_bytes / 4, "only {added} bytes added");
    assert!(
        added <= budget.total_bytes + 512,
        "{added} bytes of tool text exceed the budget of {}",
        budget.total_bytes
    );
}

#[tokio::test]
async fn large_imported_results_stay_within_the_budget() {
    assert_import_stays_within_budget(5, &"log line\n".repeat(13_334), 128_000).await;
}

#[tokio::test]
async fn many_imported_results_stay_within_a_small_window() {
    assert_import_stays_within_budget(150, &"<a>&</a> ".repeat(4_500), 8_192).await;
}

#[tokio::test]
async fn many_small_imported_results_stay_within_a_small_window() {
    assert_import_stays_within_budget(300, "ok", 8_192).await;
}
