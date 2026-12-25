//! A model can refuse the background requests whose answer becomes a title or a
//! branch summary. The refusal text must never be stored as that title or summary.

use shale_core::{ConversationId, Role};

use super::helpers::*;
use super::*;

const REFUSAL: &str = "I can't assist with that request.";
const PROMPT: &str = "How should the parser handle nested quotes";

/// The text of a reply that a safety filter stops before it is finished.
const FRAGMENT: &str = "Here is the start of";

/// The ways a provider refuses a background request: the reply, and the text in it that must
/// not be stored.
fn refused_replies() -> [(serde_json::Value, &'static str); 2] {
    [
        (
            serde_json::json!({
                "index": 0, "delta": { "refusal": REFUSAL }, "finish_reason": "stop"
            }),
            REFUSAL,
        ),
        // An Anthropic `refusal` stop reason after some text reaches the engine in this form too.
        (
            serde_json::json!({
                "index": 0, "delta": { "content": FRAGMENT }, "finish_reason": "content_filter"
            }),
            FRAGMENT,
        ),
    ]
}

/// Spawns an OpenAI-compatible server that answers chat turns but sends `refused_reply` to
/// title and compaction requests. The receiver gets one item per refused request.
async fn spawn_refusing_server(
    refused_reply: serde_json::Value,
) -> (
    String,
    mpsc::UnboundedReceiver<()>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind refusing mock server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    let (refused_tx, refused_rx) = mpsc::unbounded_channel();

    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let refused_tx = refused_tx.clone();
            let refused_reply = refused_reply.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().expect("content length");
                    }
                }
                let mut body = vec![0; content_length];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let body = String::from_utf8_lossy(&body);
                let is_background = body.contains("Generate a concise 3 to 6 word title")
                    || body.contains("Summarize the following earlier conversation turns");

                let choice = if is_background {
                    refused_reply
                } else {
                    serde_json::json!({
                        "index": 0,
                        "delta": { "content": "Track the quote depth." },
                        "finish_reason": "stop"
                    })
                };
                let chunk = serde_json::json!({ "choices": [choice] });
                let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
                if is_background {
                    let _ = refused_tx.send(());
                }
            });
        }
    });
    (base_url, refused_rx, task)
}

async fn wait_for_refusal(refused: &mut mpsc::UnboundedReceiver<()>) {
    tokio::time::timeout(Duration::from_secs(10), refused.recv())
        .await
        .expect("the background request should reach the provider")
        .expect("mock server is running");
}

/// Starts an engine against `base_url` and completes one chat turn that sends [`PROMPT`].
async fn engine_with_one_turn(
    base_url: String,
) -> (
    shale_app::EngineHandle,
    shale_app::CoreEventReceiver,
    Arc<Store>,
    ConversationId,
) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: PROMPT.into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished { status, .. } => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
    (handle, rx, store, conversation_id)
}

#[tokio::test]
async fn refused_title_requests_keep_the_title_from_the_prompt() {
    for (reply, _) in refused_replies() {
        check_refused_title(reply).await;
    }
}

async fn check_refused_title(reply: serde_json::Value) {
    let (base_url, mut refused, server) = spawn_refusing_server(reply).await;
    let (handle, mut rx, store, conversation_id) = engine_with_one_turn(base_url).await;

    // The automatic title request runs in the background after the first turn.
    wait_for_refusal(&mut refused).await;

    // Regenerating always ends in a notification, so it also bounds the wait for a wrong
    // title from the automatic request above.
    handle
        .send(AppCommand::RegenerateTitle {
            conversation_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            local_only: false,
        })
        .unwrap();
    wait_for_refusal(&mut refused).await;
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } => {
            assert_eq!(conversation.title, PROMPT);
            None
        }
        CoreEvent::Notification { title, .. } if title == "Title Updated" => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_conversation(conversation_id).unwrap().title,
        PROMPT
    );

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn refused_compaction_uses_the_offline_summary_and_keeps_every_message() {
    for (reply, refused_text) in refused_replies() {
        check_refused_compaction(reply, refused_text).await;
    }
}

async fn check_refused_compaction(reply: serde_json::Value, refused_text: &str) {
    let (base_url, mut refused, server) = spawn_refusing_server(reply).await;
    let (handle, mut rx, store, _title_conv_id) = engine_with_one_turn(base_url).await;
    // Let the automatic title request finish, so the next refusal is the compaction's.
    wait_for_refusal(&mut refused).await;

    let conv = shale_core::Conversation::new("Refused Compaction");
    let conversation_id = conv.id;
    store.create_conversation(&conv).unwrap();
    let user0 = shale_core::Message::user(conversation_id, None, PROMPT);
    store.insert_message(&user0).unwrap();
    let reply0 = shale_core::Message::assistant(
        conversation_id,
        Some(user0.id),
        ProviderKind::OpenAiCompatible,
        "mock-model",
        "Track the quote depth.",
        MessageStatus::Complete,
    );
    store.insert_message(&reply0).unwrap();
    let original_leaf = reply0.id;
    let mut parent = original_leaf;
    for i in 0..3 {
        let user =
            shale_core::Message::user(conversation_id, Some(parent), format!("Follow-up {i}"));
        store.insert_message(&user).unwrap();
        let reply = shale_core::Message::assistant(
            conversation_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "mock-model",
            format!("Reply {i}"),
            MessageStatus::Complete,
        );
        store.insert_message(&reply).unwrap();
        parent = reply.id;
    }
    store
        .set_active_leaf(conversation_id, Some(parent))
        .unwrap();
    let before = store.load_tree(conversation_id).unwrap();

    handle
        .send(AppCommand::CompactBranch {
            conversation_id,
            pivot_message_id: Some(parent),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    wait_for_refusal(&mut refused).await;
    let summary_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::BranchCompacted {
            summary_message_id, ..
        } => Some(summary_message_id),
        CoreEvent::BranchCompactionFailed { reason, .. } => panic!("compaction failed: {reason}"),
        _ => None,
    })
    .await;

    let after = store.load_tree(conversation_id).unwrap();
    let summary = after.get(summary_id).expect("summary message");
    assert_eq!(summary.role, Role::System);
    assert!(
        !summary.content.contains(refused_text),
        "the refused reply was saved as the summary: {}",
        summary.content
    );
    assert!(
        summary.content.contains("## Open Tasks") && summary.content.contains(PROMPT),
        "expected the offline summary, got: {}",
        summary.content
    );
    let contents = |tree: &shale_core::ConversationTree| -> Vec<String> {
        tree.active_path(original_leaf)
            .iter()
            .map(|message| message.content.clone())
            .collect()
    };
    assert_eq!(contents(&after), [PROMPT, "Track the quote depth."]);
    assert_eq!(contents(&after), contents(&before));

    handle.shutdown();
    server.abort();
}
