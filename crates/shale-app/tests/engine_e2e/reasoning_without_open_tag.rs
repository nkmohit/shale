//! Issue #447: servers that stream `reasoning…</think>answer` without `<think>`.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

const MODEL: &str = "prod-reasoner";

/// Starts a server that answers one chat request with the frames sent through the
/// returned channel, so that a test controls what has arrived at any time.
async fn spawn_scripted_server() -> (String, mpsc::UnboundedSender<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0u8; 16 * 1024];
            let read = socket.read(&mut request).await.unwrap_or(0);
            if !String::from_utf8_lossy(&request[..read]).contains("/chat/completions") {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                .await;
            while let Some(frame) = frames_rx.recv().await {
                if socket.write_all(frame.as_bytes()).await.is_err() {
                    break;
                }
            }
        }
    });
    (base_url, frames_tx)
}

fn content_frame(content: &str) -> String {
    let payload =
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "content": content } }] });
    format!("data: {payload}\n\n")
}

struct Session {
    handle: shale_app::EngineHandle,
    rx: mpsc::UnboundedReceiver<CoreEvent>,
    store: Arc<Store>,
    frames: mpsc::UnboundedSender<String>,
}

async fn start_session(config: EngineConfig) -> Session {
    let (base_url, frames) = spawn_scripted_server().await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        config,
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;
    Session {
        handle,
        rx,
        store,
        frames,
    }
}

async fn send_message(session: &mut Session) -> shale_core::ConversationId {
    session
        .handle
        .send(AppCommand::CreateConversation {
            title: Some("Reasoning".into()),
            folder_id: None,
            preset_id: None,
        })
        .unwrap();
    let conversation_id = recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } => Some(tree.conversation().id),
        _ => None,
    })
    .await;
    session
        .handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Hi".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MODEL.into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .unwrap();
    conversation_id
}

/// Whether the user stops the reply or the server fails, text that was held back
/// because of an unfinished or undecided tag is stored and shown.
#[tokio::test]
async fn stop_and_errors_keep_held_back_text_in_chat() {
    let reasoning = "step 1\nstep 2.";
    for (tail, stored_content, stored_reasoning) in [
        ("</think>", "", Some(reasoning)),
        ("</thi", "step 1\nstep 2.</thi", None),
    ] {
        for is_stopped in [true, false] {
            let mut session = start_session(test_engine_config()).await;
            let conversation_id = send_message(&mut session).await;
            // The visible text shows that the held-back tail in the same frame arrived.
            session
                .frames
                .send(content_frame(&format!("{reasoning}{tail}")))
                .unwrap();

            // Follow the events as the UI does.
            let mut shown = (String::new(), None);
            let mut end_requested = false;
            let message_id = recv_until(&mut session.rx, Duration::from_secs(5), |ev| {
                match ev {
                    CoreEvent::StreamDelta { text_delta, .. } => shown.0.push_str(&text_delta),
                    CoreEvent::StreamTextWasReasoning { content_start, .. } => {
                        shale_core::move_text_to_reasoning(
                            &mut shown.0,
                            &mut shown.1,
                            content_start,
                        );
                    }
                    CoreEvent::StreamFinished {
                        message_id, status, ..
                    } => {
                        assert!(is_stopped);
                        assert_eq!(status, MessageStatus::Cancelled);
                        return Some(message_id);
                    }
                    CoreEvent::StreamError { message_id, .. } => {
                        assert!(!is_stopped);
                        return Some(message_id);
                    }
                    _ => {}
                }
                if shown.0 == reasoning && !end_requested {
                    end_requested = true;
                    if is_stopped {
                        session
                            .handle
                            .send(AppCommand::StopGeneration {
                                conversation_id,
                                message_id: None,
                            })
                            .unwrap();
                    } else {
                        let error = "data: {\"error\":{\"message\":\"overloaded\"}}\n\n";
                        session.frames.send(error.into()).unwrap();
                    }
                }
                None
            })
            .await;

            let context = format!("tail={tail:?} stopped={is_stopped}");
            assert_eq!(shown.0, stored_content, "{context}");
            assert_eq!(shown.1.as_deref(), stored_reasoning, "{context}");
            let stored = session.store.get_message(message_id).unwrap();
            assert_eq!(stored.content, stored_content, "{context}");
            assert_eq!(stored.reasoning.as_deref(), stored_reasoning, "{context}");
            session.handle.shutdown();
        }
    }
}

/// Reasoning of any length leaves the answer when its closing tag arrives, also in
/// the copy that checkpoints already stored.
#[tokio::test]
async fn long_reasoning_moves_out_of_the_stored_answer_while_streaming() {
    let mut session = start_session(EngineConfig {
        // Checkpoint after every delta.
        stream_persist_interval: Duration::ZERO,
        ..test_engine_config()
    })
    .await;
    send_message(&mut session).await;

    let part = "Let me check this step again.\n".repeat(1_000);
    let reasoning = part.repeat(5);
    assert!(reasoning.len() > 128 * 1024);
    for _ in 0..5 {
        session.frames.send(content_frame(&part)).unwrap();
    }
    let mut received = 0;
    let message_id = recv_until(&mut session.rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamDelta {
            message_id,
            text_delta,
            ..
        } => {
            received += text_delta.len();
            (received == reasoning.len()).then_some(message_id)
        }
        _ => None,
    })
    .await;
    wait_for_stored(&session.store, message_id, &reasoning, None).await;

    session
        .frames
        .send(content_frame("</think>\n\n## Answer"))
        .unwrap();
    wait_for_stored(&session.store, message_id, "## Answer", Some(&reasoning)).await;
    session.handle.shutdown();
}

/// Waits until a checkpoint of the running reply has stored exactly this text.
async fn wait_for_stored(
    store: &Store,
    message_id: shale_core::MessageId,
    content: &str,
    reasoning: Option<&str>,
) {
    let stored = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let stored = store.get_message(message_id).unwrap();
            if stored.content == content && stored.reasoning.as_deref() == reasoning {
                return stored;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stored message must match the streamed one");
    assert_eq!(stored.status, MessageStatus::Streaming);
}

#[tokio::test]
async fn stopped_arena_column_keeps_held_back_reasoning() {
    let mut session = start_session(test_engine_config()).await;
    session
        .handle
        .send(AppCommand::RunArena {
            prompt: "Hi".into(),
            // The server answers only one of them. The other waits until Stop.
            targets: vec![
                ArenaTarget::new(
                    ProviderKind::OpenAiCompatible,
                    MODEL,
                    ModelParams::default(),
                );
                2
            ],
        })
        .unwrap();
    session
        .frames
        .send(content_frame("step 1.</think>"))
        .unwrap();
    let (session_id, answered) =
        recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ArenaDelta {
                session_id,
                column_index,
                ..
            } => Some((session_id, column_index)),
            _ => None,
        })
        .await;
    session
        .handle
        .send(AppCommand::StopArena { session_id })
        .unwrap();

    let mut was_reasoning = false;
    recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaTextWasReasoning { column_index, .. } => {
            was_reasoning = column_index == answered;
            None
        }
        CoreEvent::ArenaColumnFinished {
            column_index,
            status,
            ..
        } if column_index == answered => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(())
        }
        _ => None,
    })
    .await;
    assert!(was_reasoning, "the UI must be told before the column ends");
    let stored = session.store.load_arena_session(session_id).unwrap();
    assert_eq!(stored.columns[answered].content, "");
    assert_eq!(
        stored.columns[answered].reasoning.as_deref(),
        Some("step 1.")
    );
    session.handle.shutdown();
}
