//! Issue #444: stored reasoning goes back only to the provider card and endpoint
//! that wrote it. SQLite, reloading and forking keep that origin. An export file
//! does not contain it, and an import never takes it from a file.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use futures::StreamExt;
use serde_json::{Value, json};
use shale_core::{
    Conversation, ConversationId, ConversationTree, Message, MessageStatus, ModelParams,
    ProviderConfig, ProviderKind, SecretKey, ToolCallOutput, ToolCallRecord,
};
use shale_providers::{ChatRequest, build_provider};
use shale_store::importers::ImportOptions;
use shale_store::{MemorySecretStore, Store, export_conversation_json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const THOUGHT: &str = "private-thought";

fn open_store() -> Store {
    Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("store")
}

/// Accepts one request, answers 401 (which is never retried) and returns the body.
async fn receive_body(listener: &TcpListener) -> String {
    let (mut socket, _) = listener.accept().await.expect("accept");
    let mut request = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.expect("read request");
        assert!(read > 0, "request ended early");
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request);
        let Some((headers, body)) = text.split_once("\r\n\r\n") else {
            continue;
        };
        let length: usize = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .expect("content-length");
        if body.len() >= length {
            let body = body.to_owned();
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .expect("respond");
            return body;
        }
    }
}

/// Body of the request that `card` sends for the active branch of `conversation`.
async fn request_body(
    listener: &TcpListener,
    card: &ProviderConfig,
    model: &str,
    store: &Store,
    conversation: ConversationId,
) -> String {
    let tree = store.load_tree(conversation).expect("load tree");
    let leaf = tree.conversation().active_leaf.expect("active leaf");
    let messages: Vec<Message> = tree.active_path(leaf).into_iter().cloned().collect();
    assert_eq!(messages.len(), 3);
    let provider = build_provider(card, Some(SecretKey::new("test-key"))).expect("provider");
    let send = async {
        let request = ChatRequest::new(model, messages, ModelParams::default());
        if let Ok(mut stream) = provider
            .stream_chat(request, CancellationToken::new())
            .await
        {
            while stream.next().await.is_some() {}
        }
    };
    let (body, ()) = tokio::join!(receive_body(listener), send);
    body
}

#[tokio::test]
async fn only_the_origin_gets_reasoning_back_and_an_imported_chat_has_none() {
    for (kind, model, state) in [
        (
            ProviderKind::OpenAiCompatible,
            "some-model",
            json!({ "reasoning_content": THOUGHT }),
        ),
        (
            ProviderKind::Anthropic,
            "claude-sonnet-4-20250514",
            json!({ "thinking_blocks": [
                { "type": "thinking", "thinking": THOUGHT, "signature": "sig" }
            ] }),
        ),
        (
            ProviderKind::Google,
            "gemini-3-pro-preview",
            json!({ "thoughtSignature": THOUGHT }),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let mut card = ProviderConfig::for_kind(kind);
        card.base_url = format!("http://{}/v1", listener.local_addr().expect("address"));
        let origin = build_provider(&card, Some(SecretKey::new("test-key")))
            .expect("provider")
            .reasoning_origin()
            .expect("origin");

        // A finished tool round, followed by a new question.
        let mut tree = ConversationTree::new(Conversation::new("Reasoning"));
        let id = tree.conversation().id;
        let question = tree
            .insert_message(Message::user(id, None, "Read it"))
            .expect("question");
        let mut reply = Message::assistant(
            id,
            Some(question),
            kind,
            model,
            "Reading.",
            MessageStatus::Complete,
        );
        reply.reasoning = Some(THOUGHT.into());
        reply.reasoning_origin = Some(origin.clone());
        let mut call = ToolCallRecord::pending("fs", "read", json!({}));
        call.provider_call_id = Some("call_1".into());
        call.provider_state = Some(state);
        call.output = Some(ToolCallOutput {
            content: "ok".into(),
            is_error: false,
            structured_content: None,
            parts: Vec::new(),
        });
        reply.tool_calls.push(call);
        let reply = tree.insert_message(reply).expect("reply");
        let follow_up = tree
            .insert_message(Message::user(id, Some(reply), "And now?"))
            .expect("follow-up");
        let store = open_store();
        store.save_tree(&tree).expect("save");
        let fork = tree.fork_from(follow_up, "Fork").expect("fork");
        store.save_tree(&fork).expect("save fork");

        for conversation in [id, fork.conversation().id] {
            let body = request_body(&listener, &card, model, &store, conversation).await;
            assert!(body.contains(THOUGHT), "{kind:?}: {body}");
        }
        let mut moved = card.clone();
        moved.base_url.push_str("/other");
        let body = request_body(&listener, &moved, model, &store, id).await;
        assert!(!body.contains(THOUGHT), "{kind:?}, edited URL: {body}");

        let export = export_conversation_json(&store.load_tree(id).expect("load")).expect("export");
        assert!(!export.contains("reasoning_origin"), "{kind:?}: {export}");
        assert!(!export.contains(&origin), "{kind:?}: {export}");

        // A file that names this very card and endpoint must not be believed.
        let mut file: Value = serde_json::from_str(&export).expect("export JSON");
        for message in file["messages"].as_array_mut().expect("messages") {
            message["reasoning_origin"] = json!(origin);
        }
        let other_computer = open_store();
        other_computer
            .import_auto(file.to_string().as_bytes(), ImportOptions::default())
            .expect("import");
        let imported = other_computer
            .get_message(reply.to_foreign())
            .expect("imported reply");
        assert_eq!(imported.reasoning.as_deref(), Some(THOUGHT));
        assert!(imported.tool_calls[0].provider_state.is_some());
        assert_eq!(imported.reasoning_origin, None);
        let body = request_body(&listener, &card, model, &other_computer, id.to_foreign()).await;
        assert!(!body.contains(THOUGHT), "{kind:?}, imported: {body}");
    }
}
