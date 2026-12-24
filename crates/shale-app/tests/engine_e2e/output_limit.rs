//! Issue #467: replies cut off by the output limit are flagged, and **Continue**
//! extends them inside the same message.

use super::helpers::*;
use super::*;
use serde_json::{Value, json};
use shale_core::{ConversationId, MessageId, Role, StopReason, TokenUsage};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const MODEL: &str = "mock-writer";
const TRUNCATED: MessageStatus = MessageStatus::EndedEarly(StopReason::OutputLimit);

/// One scripted chat completion: text plus finish reason, or an HTTP error.
enum Reply {
    Text(&'static str, &'static str),
    HttpError,
    /// Sends the text, then keeps the connection open until the client leaves.
    Hang(&'static str),
}

type Requests = Arc<std::sync::Mutex<Vec<Value>>>;

/// Serves `replies` in order to `stream: true` requests and records their bodies.
async fn spawn_scripted_server(replies: Vec<Reply>) -> (String, Requests) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Requests::default();
    let recorded = Arc::clone(&requests);
    tokio::spawn(async move {
        let mut replies = replies.into_iter();
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let body = loop {
                let n = socket.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break Value::Null;
                }
                buf.extend_from_slice(&tmp[..n]);
                let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let len = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0usize);
                if buf.len() >= pos + 4 + len {
                    break serde_json::from_slice(&buf[pos + 4..]).unwrap_or(Value::Null);
                }
            };
            // Anything but a chat stream (such as model discovery) is not scripted.
            let reply = if body["stream"] == json!(true) {
                recorded.lock().unwrap().push(body);
                replies.next().unwrap_or(Reply::HttpError)
            } else {
                Reply::HttpError
            };
            let chunk = |delta: Value, finish: Value| {
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
                )
            };
            const HEAD: &str =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            match reply {
                Reply::HttpError => {
                    let _ = socket
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
                Reply::Text(text, finish) => {
                    let usage = json!({"choices": [], "usage": {
                        "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}});
                    let sse = format!(
                        "{HEAD}{}{}data: {usage}\n\ndata: [DONE]\n\n",
                        chunk(json!({"content": text}), Value::Null),
                        chunk(json!({}), json!(finish)),
                    );
                    let _ = socket.write_all(sse.as_bytes()).await;
                }
                Reply::Hang(text) => {
                    let sse = format!("{HEAD}{}", chunk(json!({"content": text}), Value::Null));
                    let _ = socket.write_all(sse.as_bytes()).await;
                    tokio::spawn(
                        async move { while socket.read(&mut tmp).await.unwrap_or(0) > 0 {} },
                    );
                }
            }
        }
    });
    (base_url, requests)
}

struct Harness {
    handle: shale_app::EngineHandle,
    rx: shale_app::CoreEventReceiver,
    store: Arc<Store>,
    requests: Requests,
    conversation_id: ConversationId,
}

impl Harness {
    /// Starts an engine against `replies` and sends the first user message.
    async fn start(replies: Vec<Reply>) -> Self {
        let (base_url, requests) = spawn_scripted_server(replies).await;
        let secrets = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store.clone(),
            secrets,
            test_engine_config(),
        );
        wait_bootstrap(&mut rx).await;
        configure_openai_compat_provider(
            &handle,
            &mut rx,
            base_url,
            ProviderKind::OpenAiCompatible,
        )
        .await;
        let harness = Self {
            handle,
            rx,
            store,
            requests,
            conversation_id: ConversationId::new(),
        };
        harness.send("Short essay");
        harness
    }

    fn send(&self, content: &str) {
        self.handle
            .send(AppCommand::SendMessage {
                conversation_id: self.conversation_id,
                parent_id: None,
                content: content.into(),
                attachments: Vec::new(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: MODEL.into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
    }

    fn continue_reply(&self, message_id: MessageId) {
        self.handle
            .send(AppCommand::ContinueReply {
                conversation_id: self.conversation_id,
                assistant_message_id: message_id,
                provider_id: None,
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
    }

    async fn finished(&mut self) -> (MessageId, MessageStatus, Option<TokenUsage>) {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                message_id,
                status,
                usage,
                ..
            } => Some((message_id, status, usage)),
            CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
            _ => None,
        })
        .await
    }

    async fn notification(&mut self) -> String {
        recv_until(&mut self.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, .. } => Some(title),
            _ => None,
        })
        .await
    }

    fn request_messages(&self, index: usize) -> Vec<(String, String)> {
        self.requests.lock().unwrap()[index]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let text = |key: &str| m[key].as_str().unwrap_or_default().to_owned();
                (text("role"), text("content"))
            })
            .collect()
    }
}

#[tokio::test]
async fn text_reply_that_hits_the_output_limit_is_flagged_as_truncated() {
    let mut h = Harness::start(vec![Reply::Text("The sea is a vast bo", "length")]).await;
    let (message_id, status, _) = h.finished().await;
    assert_eq!(status, TRUNCATED);

    // The marker must survive a reload, not only live in the event.
    let stored = h.store.get_message(message_id).unwrap();
    assert_eq!(stored.status, TRUNCATED);
    assert_eq!(stored.content, "The sea is a vast bo");
    h.handle.shutdown();
}

#[tokio::test]
async fn continue_extends_the_same_message_without_a_visible_user_turn() {
    let mut h = Harness::start(vec![
        Reply::Text("The sea is a vast bo", "length"),
        Reply::Text("dy of salt water.", "stop"),
        Reply::Text("Follow-up answer.", "stop"),
    ])
    .await;
    let (message_id, _, first_usage) = h.finished().await;
    let first_usage = first_usage.unwrap();

    h.continue_reply(message_id);
    let (continued_id, status, usage) = h.finished().await;
    assert_eq!(continued_id, message_id);
    assert_eq!(status, MessageStatus::Complete);
    // Both requests were paid for, so the message carries the sum.
    assert_eq!(usage, Some(first_usage + first_usage));
    // The continuation is an entry of its own, and the first part is not counted again.
    let entry = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::CostSummaryUpdated { summary, .. } => {
            summary.by_model.into_iter().find(|b| b.model_id == MODEL)
        }
        _ => None,
    })
    .await;
    assert_eq!((entry.request_count, Some(entry.usage)), (2, usage));
    let stored = h.store.compute_cost_summary().unwrap();
    assert_eq!(stored.by_model.len(), 1);
    let entry = &stored.by_model[0];
    assert_eq!((entry.request_count, Some(entry.usage)), (2, usage));

    let tree = h.store.load_tree(h.conversation_id).unwrap();
    let path = tree.current_active_path();
    assert_eq!(path.len(), 2, "Continue must not add messages");
    assert_eq!(path[1].id, message_id);
    assert_eq!(path[1].content, "The sea is a vast body of salt water.");
    assert_eq!(path[1].status, MessageStatus::Complete);
    assert_eq!(path[1].usage, usage);

    // The model saw its partial text and a request-only instruction.
    let sent = h.request_messages(1);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1], ("assistant".into(), "The sea is a vast bo".into()));
    assert_eq!(sent[2].0, "user");
    assert!(sent[2].1.contains("cut off"));

    // Later turns replay the joined reply and never the instruction.
    h.send("Thanks");
    h.finished().await;
    let sent = h.request_messages(2);
    assert_eq!(
        sent.iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>(),
        [
            "Short essay",
            "The sea is a vast body of salt water.",
            "Thanks"
        ]
    );
    h.handle.shutdown();
}

#[tokio::test]
async fn continue_resumes_a_stopped_reply_and_ignores_a_repeated_click() {
    let mut h = Harness::start(vec![
        Reply::Hang("Partial "),
        Reply::Hang("answer "),
        Reply::Text("never requested", "stop"),
    ])
    .await;
    let mut deltas = String::new();
    for (expected, resume_after) in [("Partial ", true), ("Partial answer ", false)] {
        let message_id = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamDelta {
                message_id,
                text_delta,
                ..
            } => {
                deltas.push_str(&text_delta);
                (deltas == expected).then_some(message_id)
            }
            _ => None,
        })
        .await;
        h.handle
            .send(AppCommand::StopGeneration {
                conversation_id: h.conversation_id,
                message_id: Some(message_id),
            })
            .unwrap();
        let (_, status, usage) = h.finished().await;
        assert_eq!(status, MessageStatus::Cancelled);
        assert!(usage.is_some_and(|u| u.output_tokens > 0));
        let stored = h.store.get_message(message_id).unwrap();
        assert_eq!(stored.content, expected);
        assert_eq!(stored.usage, usage);
        if resume_after {
            // The second click arrives while the first one's run is live. It must
            // neither stop nor restart that run.
            h.continue_reply(message_id);
            h.continue_reply(message_id);
        }
    }
    assert_eq!(h.requests.lock().unwrap().len(), 2);
    let tree = h.store.load_tree(h.conversation_id).unwrap();
    assert_eq!(tree.len(), 2);
    h.handle.shutdown();
}

#[tokio::test]
async fn failed_continue_keeps_the_partial_reply_and_its_marker() {
    let mut h = Harness::start(vec![
        Reply::Text("Half an ans", "length"),
        Reply::HttpError,
        Reply::Text("wer.", "stop"),
    ])
    .await;
    let (message_id, _, usage) = h.finished().await;

    h.continue_reply(message_id);
    let (_, status, usage_after) = h.finished().await;
    assert_eq!(status, TRUNCATED);
    assert_eq!(usage_after, usage);
    assert_eq!(h.notification().await, "Continue Failed");
    let stored = h.store.get_message(message_id).unwrap();
    assert_eq!(
        (stored.content.as_str(), stored.status),
        ("Half an ans", TRUNCATED)
    );

    // The same reply can be retried.
    h.continue_reply(message_id);
    assert_eq!(h.finished().await.1, MessageStatus::Complete);
    assert_eq!(
        h.store.get_message(message_id).unwrap().content,
        "Half an answer."
    );
    h.handle.shutdown();
}

#[tokio::test]
async fn continue_refuses_finished_replies_and_replies_with_later_messages() {
    let mut h = Harness::start(vec![
        Reply::Text("Cut o", "length"),
        Reply::Text("Done.", "stop"),
    ])
    .await;
    let (truncated_id, _, _) = h.finished().await;
    h.send("Next");
    let (complete_id, _, _) = h.finished().await;

    for id in [truncated_id, complete_id] {
        let before = h.store.get_message(id).unwrap();
        assert_eq!(before.role, Role::Assistant);
        h.continue_reply(id);
        assert_eq!(h.notification().await, "Cannot Continue");
        assert_eq!(h.store.get_message(id).unwrap(), before);
    }
    assert_eq!(h.requests.lock().unwrap().len(), 2);
    h.handle.shutdown();
}

#[tokio::test]
async fn full_context_window_is_marked_but_cannot_be_continued() {
    let mut h = Harness::start(vec![Reply::Text("Cut o", "model_context_window_exceeded")]).await;
    let (message_id, status, _) = h.finished().await;
    assert_eq!(status, MessageStatus::EndedEarly(StopReason::ContextWindow));
    assert_eq!(h.notification().await, "Reply Stopped Early");

    h.continue_reply(message_id);
    assert_eq!(h.notification().await, "Cannot Continue");
    assert_eq!(h.requests.lock().unwrap().len(), 1);
    h.handle.shutdown();
}

#[tokio::test]
async fn second_window_and_edit_during_continue_keep_the_joined_text() {
    let mut h = Harness::start(vec![
        Reply::Text("Half an ", "length"),
        Reply::Hang("answ"),
        Reply::Text("Edited answer.", "stop"),
    ])
    .await;
    let (message_id, _, _) = h.finished().await;
    h.continue_reply(message_id);
    recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamDelta { text_delta, .. } => (text_delta == "answ").then_some(()),
        _ => None,
    })
    .await;

    // Another window opens the chat: the snapshot holds both parts exactly once.
    h.handle
        .send(AppCommand::SelectConversation {
            conversation_id: h.conversation_id,
        })
        .unwrap();
    let tree = recv_until(&mut h.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree),
        _ => None,
    })
    .await;
    let shown = tree.get(message_id).unwrap();
    assert_eq!(shown.content, "Half an answ");
    assert_eq!(shown.status, MessageStatus::Streaming);

    // Editing the prompt ends the continuation but keeps its text on the old branch.
    h.handle
        .send(AppCommand::EditAndBranch {
            conversation_id: h.conversation_id,
            target_message_id: shown.parent_id.unwrap(),
            new_content: "Other essay".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let (stopped_id, status, _) = h.finished().await;
    assert_eq!((stopped_id, status), (message_id, MessageStatus::Cancelled));
    let (edited_id, _, _) = h.finished().await;
    assert_ne!(edited_id, message_id);
    assert_eq!(
        h.store.get_message(message_id).unwrap().content,
        "Half an answ"
    );
    h.handle.shutdown();
}
