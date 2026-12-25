//! Issue #447: servers that stream `reasoning…</think>answer` without `<think>`.

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

const MODEL: &str = "prod-reasoner";

/// Starts a server that answers chat requests one after the other with the frames
/// sent through the returned channel, so that a test controls what has arrived at
/// any time. A `[DONE]` frame ends a response. The bodies of the chat requests
/// arrive on the second channel.
async fn spawn_scripted_server() -> (
    String,
    mpsc::UnboundedSender<String>,
    mpsc::UnboundedReceiver<serde_json::Value>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("address"));
    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel::<String>();
    let (requests_tx, requests_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let Some((head, body)) = read_request(&mut socket).await else {
                continue;
            };
            if !head.contains("/chat/completions") {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let _ = requests_tx.send(serde_json::from_slice(&body).expect("JSON request"));
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                .await;
            while let Some(frame) = frames_rx.recv().await {
                if socket.write_all(frame.as_bytes()).await.is_err() || frame.contains("[DONE]") {
                    break;
                }
            }
        }
    });
    (base_url, frames_tx, requests_rx)
}

/// Reads the head and the complete body of one HTTP request.
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut received = Vec::new();
    loop {
        if let Some(head_len) = received.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&received[..head_len]).into_owned();
            let body_len = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map_or(0, |(_, len)| len.trim().parse().expect("content length"));
            let body = &received[head_len + 4..];
            if body.len() >= body_len {
                return Some((head, body[..body_len].to_vec()));
            }
        }
        if socket.read_buf(&mut received).await.ok()? == 0 {
            return None;
        }
    }
}

fn content_frame(content: &str) -> String {
    let payload =
        serde_json::json!({ "choices": [{ "index": 0, "delta": { "content": content } }] });
    format!("data: {payload}\n\n")
}

/// Ends a response normally.
fn finish_frame(finish_reason: &str) -> String {
    let payload = serde_json::json!({
        "choices": [{ "index": 0, "delta": {}, "finish_reason": finish_reason }]
    });
    format!("data: {payload}\n\ndata: [DONE]\n\n")
}

/// Ends a response with a call of `tool`.
fn tool_call_frame(id: &str, tool: &str) -> String {
    let payload = serde_json::json!({ "choices": [{ "index": 0, "delta": { "tool_calls": [{
        "index": 0,
        "id": id,
        "type": "function",
        "function": { "name": tool, "arguments": "{\"msg\":\"hi\"}" }
    }] } }] });
    format!("data: {payload}\n\n{}", finish_frame("tool_calls"))
}

/// How a response ends that has no answer after its closing tag.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Finish,
    Stop,
    Error,
    /// A call although the request offered no tools. Nothing shows or runs it.
    UnofferedToolCall,
}

impl End {
    /// Ends the running response, with `stop` as what the user does to stop it.
    fn apply(self, session: &Session, stop: AppCommand) {
        let frame = match self {
            Self::Stop => {
                session.handle.send(stop).unwrap();
                return;
            }
            Self::Finish => finish_frame("stop"),
            Self::Error => "data: {\"error\":{\"message\":\"overloaded\"}}\n\n".into(),
            Self::UnofferedToolCall => tool_call_frame("call_1", "echo_tool"),
        };
        session.frames.send(frame).unwrap();
    }
}

/// Follows the text of the reply as the UI does.
#[derive(Default)]
struct ShownReply {
    content: String,
    reasoning: Option<String>,
}

impl ShownReply {
    fn apply(&mut self, event: &CoreEvent) {
        match event {
            CoreEvent::StreamDelta { text_delta, .. } => self.content.push_str(text_delta),
            CoreEvent::StreamTextWasReasoning { content_start, .. } => {
                shale_core::move_text_to_reasoning(
                    &mut self.content,
                    &mut self.reasoning,
                    *content_start,
                );
            }
            _ => {}
        }
    }
}

struct Session {
    handle: shale_app::EngineHandle,
    rx: shale_app::CoreEventReceiver,
    store: Arc<Store>,
    frames: mpsc::UnboundedSender<String>,
    requests: mpsc::UnboundedReceiver<serde_json::Value>,
}

async fn start_session(config: EngineConfig) -> Session {
    let (base_url, frames, requests) = spawn_scripted_server().await;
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
        requests,
    }
}

async fn send_message(session: &mut Session) -> shale_core::ConversationId {
    session
        .handle
        .send(AppCommand::CreateConversation {
            title: Some("Reasoning".into()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .unwrap();
    let conversation_id = recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationCreated { tree, .. } => Some(tree.conversation().id),
        _ => None,
    })
    .await;
    send_message_after(session, conversation_id, None);
    conversation_id
}

fn send_message_after(
    session: &Session,
    conversation_id: shale_core::ConversationId,
    parent_id: Option<shale_core::MessageId>,
) {
    session
        .handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id,
            content: "Hi".into(),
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

async fn next_request(session: &mut Session) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(5), session.requests.recv())
        .await
        .expect("a chat request in time")
        .expect("server is running")
}

/// The text of each assistant message in a chat request.
fn assistant_texts(request: &serde_json::Value) -> Vec<&str> {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == "assistant")
        .map(|message| message["content"].as_str().unwrap_or_default())
        .collect()
}

/// However a reply ends, text without an answer after the closing tag is all the
/// user gets. It stays the answer that is shown, stored and sent back.
#[tokio::test]
async fn chat_reply_that_ends_at_the_closing_tag_keeps_its_text() {
    let line = "The closing tag is:";
    for (tail, end) in [
        ("\n</think>", End::Finish),
        ("\n</think>\n\n", End::Finish),
        ("\n</think>", End::Stop),
        ("\n</think>\n\n", End::Stop),
        ("\n</thi", End::Stop),
        ("\n</think>", End::Error),
        ("\n</think>\n\n", End::Error),
        ("\n</thi", End::Error),
    ] {
        let context = format!("{tail:?} {end:?}");
        let mut session = start_session(test_engine_config()).await;
        let conversation_id = send_message(&mut session).await;
        next_request(&mut session).await;
        let full = format!("{line}{tail}");
        // The visible text shows that the held-back tail in the same frame arrived.
        session.frames.send(content_frame(&full)).unwrap();
        recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamDelta { text_delta, .. } => {
                assert_eq!(text_delta, format!("{line}\n"), "{context}");
                Some(())
            }
            _ => None,
        })
        .await;
        let mut shown = ShownReply {
            content: format!("{line}\n"),
            reasoning: None,
        };

        end.apply(
            &session,
            AppCommand::StopGeneration {
                conversation_id,
                message_id: None,
            },
        );
        let message_id = recv_until(&mut session.rx, Duration::from_secs(5), |ev| {
            shown.apply(&ev);
            match ev {
                CoreEvent::StreamFinished {
                    message_id, status, ..
                } => {
                    let expected = if end == End::Stop {
                        MessageStatus::Cancelled
                    } else {
                        MessageStatus::Complete
                    };
                    assert_eq!(status, expected, "{context}");
                    Some(message_id)
                }
                CoreEvent::StreamError { message_id, .. } => {
                    assert_eq!(end, End::Error, "{context}");
                    Some(message_id)
                }
                _ => None,
            }
        })
        .await;

        assert_eq!(shown.content, full, "{context}");
        assert_eq!(shown.reasoning, None, "{context}");
        let stored = session.store.get_message(message_id).unwrap();
        assert_eq!(stored.content, full, "{context}");
        assert_eq!(stored.reasoning, None, "{context}");

        if end == End::Finish {
            send_message_after(&session, conversation_id, Some(message_id));
            let request = next_request(&mut session).await;
            let [sent_back] = assistant_texts(&request)[..] else {
                panic!("one earlier reply: {request}");
            };
            assert_eq!(sent_back.trim_end(), full.trim_end(), "{context}");
        }
        session.handle.shutdown();
    }
}

/// In a tool loop, each closing tag moves only the text of its own round, also when
/// a tool call follows it directly.
#[tokio::test]
async fn closing_tags_in_a_tool_loop_move_only_their_own_round() {
    let mut session = start_session(test_engine_config()).await;
    let tmp = tempfile::tempdir().unwrap();
    session
        .handle
        .send(AppCommand::SaveMcpServer {
            config: mock_stdio_mcp_config("mock-fs", &tmp.path().join("crash")),
        })
        .unwrap();
    recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if tools
                .iter()
                .any(|t| t.server_id != shale_core::BUILTIN_WEB_SERVER_ID) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
    send_message(&mut session).await;

    let mut shown = ShownReply::default();
    for (round, text) in ["step 1.\n</think>\n\nI look it up.", "step 2.</think>\n"]
        .into_iter()
        .enumerate()
    {
        let request = next_request(&mut session).await;
        let tool = request["tools"][0]["function"]["name"]
            .as_str()
            .expect("an offered tool");
        session.frames.send(content_frame(text)).unwrap();
        let call_id = format!("call_{round}");
        session
            .frames
            .send(tool_call_frame(&call_id, tool))
            .unwrap();
        let approval = recv_until(&mut session.rx, Duration::from_secs(5), |ev| {
            shown.apply(&ev);
            match ev {
                CoreEvent::ToolApprovalRequested {
                    conversation_id,
                    message_id,
                    tool_call,
                } => Some(AppCommand::ApproveToolCall {
                    conversation_id,
                    message_id,
                    tool_call_id: tool_call.id,
                    always_allow: false,
                    shown_definition: None,
                }),
                _ => None,
            }
        })
        .await;
        session.handle.send(approval).unwrap();
    }

    let request = next_request(&mut session).await;
    assert_eq!(assistant_texts(&request), ["I look it up.", ""]);
    session
        .frames
        .send(content_frame("step 3.</think>Done."))
        .unwrap();
    session.frames.send(finish_frame("stop")).unwrap();
    let message_id = recv_until(&mut session.rx, Duration::from_secs(5), |ev| {
        shown.apply(&ev);
        match ev {
            CoreEvent::StreamFinished { message_id, .. } => Some(message_id),
            _ => None,
        }
    })
    .await;

    let stored = session.store.get_message(message_id).unwrap();
    assert_eq!(stored.content, "I look it up.\n\nDone.");
    let reasoning = stored.reasoning.as_deref().expect("reasoning");
    assert_eq!(
        reasoning.split_whitespace().collect::<String>(),
        "step1.step2.step3."
    );
    assert_eq!(shown.content, stored.content);
    assert_eq!(shown.reasoning, stored.reasoning);
    session.handle.shutdown();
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

/// Arena shows no reasoning, so a column whose text moved there would be blank.
#[tokio::test]
async fn arena_column_that_ends_at_the_closing_tag_keeps_its_text() {
    let full = "step 1.</think>";
    for end in [End::Finish, End::Stop, End::Error, End::UnofferedToolCall] {
        let mut session = start_session(test_engine_config()).await;
        session
            .handle
            .send(AppCommand::RunArena {
                window_id: shale_core::WindowId::new(),
                prompt: "Hi".into(),
                // The server answers only one of them.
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
        session.frames.send(content_frame(full)).unwrap();
        let mut shown = String::new();
        let (session_id, answered) =
            recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::ArenaDelta {
                    session_id,
                    column_index,
                    text_delta,
                    ..
                } => {
                    shown.push_str(&text_delta);
                    Some((session_id, column_index))
                }
                _ => None,
            })
            .await;
        end.apply(&session, AppCommand::StopArena { session_id });

        let status = recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ArenaTextWasReasoning { .. } => panic!("{end:?}: text must stay"),
            CoreEvent::ArenaDelta { text_delta, .. } => {
                shown.push_str(&text_delta);
                None
            }
            CoreEvent::ArenaColumnFinished {
                column_index,
                status,
                ..
            } if column_index == answered => Some(status),
            _ => None,
        })
        .await;
        match end {
            End::Stop => assert_eq!(status, MessageStatus::Cancelled),
            End::Error => assert!(matches!(status, MessageStatus::Error(_)), "{status:?}"),
            End::Finish | End::UnofferedToolCall => assert_eq!(status, MessageStatus::Complete),
        }
        assert_eq!(shown, full, "{end:?}");
        let stored = session.store.load_arena_session(session_id).unwrap();
        assert_eq!(stored.columns[answered].content, full, "{end:?}");
        assert_eq!(stored.columns[answered].reasoning, None, "{end:?}");
        session.handle.shutdown();
    }
}

/// Quick Ask neither shows nor stores reasoning, so moved text would be lost.
#[tokio::test]
async fn quick_ask_that_ends_at_the_closing_tag_keeps_its_text() {
    let full = "The closing tag is:\n</think>\n";
    for end in [End::Finish, End::Stop, End::Error, End::UnofferedToolCall] {
        let mut session = start_session(test_engine_config()).await;
        let window_id = WindowId::new();
        session
            .handle
            .send(AppCommand::RunQuickAsk {
                window_id,
                request_id: 1,
                prompt: "Hi".into(),
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
                model_id: MODEL.into(),
                params: ModelParams::default(),
            })
            .unwrap();
        session.frames.send(content_frame(full)).unwrap();
        let mut shown = recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::QuickAskDelta { text_delta, .. } => Some(text_delta),
            _ => None,
        })
        .await;
        end.apply(
            &session,
            AppCommand::CancelQuickAsk {
                window_id,
                request_id: Some(1),
            },
        );
        recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::QuickAskTextWasReasoning { .. } => panic!("{end:?}: text must stay"),
            CoreEvent::QuickAskDelta { text_delta, .. } => {
                shown.push_str(&text_delta);
                None
            }
            CoreEvent::QuickAskCompleted { status, .. } => {
                let expected = if end == End::Stop {
                    MessageStatus::Cancelled
                } else {
                    MessageStatus::Complete
                };
                assert_eq!(status, expected, "{end:?}");
                Some(())
            }
            CoreEvent::QuickAskError { .. } => {
                assert_eq!(end, End::Error);
                Some(())
            }
            _ => None,
        })
        .await;
        assert_eq!(shown, full, "{end:?}");
        session.handle.shutdown();
    }
}

/// A title request that stops after the reasoning has no title in it.
#[tokio::test]
async fn reasoning_without_an_answer_does_not_become_the_title() {
    let mut session = start_session(test_engine_config()).await;
    let conversation_id = send_message(&mut session).await;
    next_request(&mut session).await;
    session.frames.send(content_frame("Hello.")).unwrap();
    session.frames.send(finish_frame("stop")).unwrap();
    recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished { .. } => Some(()),
        _ => None,
    })
    .await;

    session
        .handle
        .send(AppCommand::RegenerateTitle {
            conversation_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: MODEL.into(),
            local_only: false,
        })
        .unwrap();
    next_request(&mut session).await;
    // Shale asks once more after a reply without an answer.
    for _ in 0..2 {
        session
            .frames
            .send(content_frame("The user greets me.\n</think>"))
            .unwrap();
        session.frames.send(finish_frame("length")).unwrap();
    }
    let title = recv_until(&mut session.rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationUpdated { conversation } if conversation.title != "Reasoning" => {
            Some(conversation.title)
        }
        _ => None,
    })
    .await;
    assert_eq!(title, "Hi");
    session.handle.shutdown();
}
