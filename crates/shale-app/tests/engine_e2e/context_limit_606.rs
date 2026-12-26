use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use shale_core::{
    ActivePreset, AppCommand, AppPreferences, AutoContextMode, Conversation, CoreEvent, Message,
    MessageStatus, ModelParams, ProviderKind,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::ShaleEngine;
use super::helpers::{configure_openai_compat_provider, recv_until, test_engine_config};

#[derive(Clone, Copy)]
enum ChatBehavior {
    FailFirstContextLengthThenSucceed,
    AlwaysFailContextLength,
    DelayFirstCompaction,
    AlwaysSucceed,
}

async fn read_http_body(stream: &mut tokio::net::TcpStream) -> (String, String) {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.expect("read request");
        if n == 0 {
            return (String::new(), String::new());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = headers
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut chunk).await.expect("read body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    (headers, body)
}

async fn write_sse_reply(stream: &mut tokio::net::TcpStream, text: &str) {
    let body = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"ctx-test\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":{}}}}}]}}\n\n\
         data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"ctx-test\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":50,\"completion_tokens\":5,\"total_tokens\":55}}}}\n\n\
         data: [DONE]\n\n",
        serde_json::to_string(text).unwrap()
    );
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
}

async fn spawn_context_mock_server(
    behavior: ChatBehavior,
    model_context_window: u32,
) -> (
    String,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<tokio::sync::Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let chat_requests = Arc::new(AtomicUsize::new(0));
    let compact_requests = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let chat_counter = chat_requests.clone();
    let compact_counter = compact_requests.clone();
    let bodies_sink = seen_bodies.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let chat_counter = chat_counter.clone();
            let compact_counter = compact_counter.clone();
            let bodies_sink = bodies_sink.clone();
            tokio::spawn(async move {
                let (headers, body) = read_http_body(&mut stream).await;
                let request_line = headers.lines().next().unwrap_or("");
                if request_line.starts_with("GET ") && request_line.contains("/models") {
                    let json = serde_json::json!({
                        "data": [{
                            "id": "ctx-test",
                            "object": "model",
                            "context_length": model_context_window,
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
                if body.contains("earlier conversation turns")
                    || body.contains("partial conversation summaries")
                {
                    compact_counter.fetch_add(1, Ordering::SeqCst);
                    if matches!(behavior, ChatBehavior::DelayFirstCompaction) {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                    write_sse_reply(&mut stream, "Summary: concise earlier context.").await;
                    return;
                }
                let attempt = chat_counter.fetch_add(1, Ordering::SeqCst);
                bodies_sink.lock().await.push(body);
                match behavior {
                    ChatBehavior::FailFirstContextLengthThenSucceed if attempt == 0 => {
                        let json = r#"{"error":{"message":"This model's maximum context length is 8192 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    ChatBehavior::AlwaysFailContextLength | ChatBehavior::DelayFirstCompaction => {
                        let json = r#"{"error":{"message":"This model's maximum context length is 8192 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    }
                    ChatBehavior::FailFirstContextLengthThenSucceed
                    | ChatBehavior::AlwaysSucceed => {
                        write_sse_reply(&mut stream, "Recovered reply ok.").await;
                    }
                }
            });
        }
    });
    (
        format!("http://{addr}/v1"),
        chat_requests,
        compact_requests,
        seen_bodies,
        server,
    )
}

async fn setup_engine_with_history(
    base_url: String,
    auto_context_mode: AutoContextMode,
    history_messages: Vec<(&str, &str)>,
    refresh_models: bool,
) -> (
    shale_app::EngineHandle,
    shale_app::CoreEventReceiver,
    Arc<Store>,
    shale_core::ConversationId,
) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut got_prefs = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && got_prefs) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::PreferencesLoaded { .. } => got_prefs = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");

    let prefs = AppPreferences {
        auto_context_mode,
        auto_compact_threshold_pct: 90,
        ..AppPreferences::default()
    };
    handle
        .send(AppCommand::SavePreferences {
            preferences: prefs,
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences.auto_context_mode == auto_context_mode =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    configure_openai_compat_provider(&handle, &mut rx, base_url, ProviderKind::OpenAiCompatible)
        .await;

    if refresh_models {
        handle
            .send(AppCommand::RefreshModels {
                provider_id: None,
                provider: ProviderKind::OpenAiCompatible,
            })
            .unwrap();
        recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
            CoreEvent::ModelsUpdated { models, .. }
                if models.iter().any(|m| m.id == "ctx-test") =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    }

    let conv = Conversation::new("Context limit test");
    let conv_id = conv.id;
    store.create_conversation(&conv).unwrap();
    let mut parent = None;
    for (role, text) in history_messages {
        let msg = match role {
            "system" => Message::system(conv_id, parent, text),
            "assistant" => Message::assistant(
                conv_id,
                parent,
                ProviderKind::OpenAiCompatible,
                "ctx-test",
                text,
                MessageStatus::Complete,
            ),
            _ => Message::user(conv_id, parent, text),
        };
        store.insert_message(&msg).unwrap();
        parent = Some(msg.id);
    }
    store.set_active_leaf(conv_id, parent).unwrap();

    (handle, rx, store, conv_id)
}

#[tokio::test]
async fn auto_compact_retries_once_on_context_length_exceeded_and_preserves_user_message() {
    let (base_url, chat_reqs, compact_reqs, bodies, server) =
        spawn_context_mock_server(ChatBehavior::FailFirstContextLengthThenSucceed, 8_192).await;
    let long_earlier = "earlier verbose detail ".repeat(200);
    let (handle, mut rx, store, conv_id) = setup_engine_with_history(
        base_url,
        AutoContextMode::AutoCompact,
        vec![("user", &long_earlier), ("assistant", &long_earlier)],
        false,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Final user question that must survive.".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected StreamError: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(compact_reqs.load(Ordering::SeqCst), 1);
    assert_eq!(chat_reqs.load(Ordering::SeqCst), 2);
    let seen = bodies.lock().await;
    assert!(seen[1].contains("Summary: concise earlier context."));
    assert!(seen[1].contains("Final user question that must survive."));

    let tree = store.load_tree(conv_id).unwrap();
    assert!(
        tree.all_messages()
            .any(|m| m.content == "Final user question that must survive."),
        "user message must always remain persisted"
    );
    server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn auto_compact_retry_is_bounded_to_one_retry_and_off_mode_never_retries() {
    // 1. AutoCompact loops at most once when the provider keeps rejecting with context_length_exceeded.
    let (base_url, chat_reqs, compact_reqs, _, server) =
        spawn_context_mock_server(ChatBehavior::AlwaysFailContextLength, 8_192).await;
    let long_earlier = "repeated oversized context ".repeat(200);
    let (handle, mut rx, store, conv_id) = setup_engine_with_history(
        base_url,
        AutoContextMode::AutoCompact,
        vec![("user", &long_earlier), ("assistant", &long_earlier)],
        false,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Keep me safe.".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();

    let err = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamError {
            conversation_id,
            error,
            ..
        } if conversation_id == conv_id => Some(error),
        _ => None,
    })
    .await;
    assert!(err.contains("maximum context length"), "got: {err}");
    assert_eq!(compact_reqs.load(Ordering::SeqCst), 1);
    assert_eq!(
        chat_reqs.load(Ordering::SeqCst),
        2,
        "must send initial request + at most one retry"
    );
    assert!(
        store
            .load_tree(conv_id)
            .unwrap()
            .all_messages()
            .any(|m| m.content == "Keep me safe.")
    );
    server.abort();
    handle.shutdown();

    // 2. Off mode never compacts or retries.
    let (base_url_off, chat_reqs_off, compact_reqs_off, _, server_off) =
        spawn_context_mock_server(ChatBehavior::AlwaysFailContextLength, 8_192).await;
    let (handle_off, mut rx_off, _, conv_off) = setup_engine_with_history(
        base_url_off,
        AutoContextMode::Off,
        vec![("user", &long_earlier), ("assistant", &long_earlier)],
        false,
    )
    .await;
    handle_off
        .send(AppCommand::SendMessage {
            conversation_id: conv_off,
            parent_id: None,
            content: "Do not auto compact.".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();
    recv_until(&mut rx_off, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamError {
            conversation_id, ..
        } if conversation_id == conv_off => Some(()),
        _ => None,
    })
    .await;
    assert_eq!(compact_reqs_off.load(Ordering::SeqCst), 0);
    assert_eq!(chat_reqs_off.load(Ordering::SeqCst), 1);
    server_off.abort();
    handle_off.shutdown();
}

#[tokio::test]
async fn auto_compact_retry_respects_cancellation_without_sending_retry() {
    let (base_url, chat_reqs, compact_reqs, _, server) =
        spawn_context_mock_server(ChatBehavior::DelayFirstCompaction, 8_192).await;
    let long_earlier = "large context turn ".repeat(200);
    let (handle, mut rx, store, conv_id) = setup_engine_with_history(
        base_url,
        AutoContextMode::AutoCompact,
        vec![("user", &long_earlier), ("assistant", &long_earlier)],
        false,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Cancel me cleanly.".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();

    // Wait until compaction request has actually hit the mock server.
    tokio::time::timeout(Duration::from_secs(3), async {
        while compact_reqs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("compaction request started");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;

    assert_eq!(chat_reqs.load(Ordering::SeqCst), 1);
    assert!(
        store
            .load_tree(conv_id)
            .unwrap()
            .all_messages()
            .any(|m| m.content == "Cancel me cleanly.")
    );
    server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn drop_oldest_trims_outgoing_request_and_emits_stream_context_trimmed() {
    let (base_url, _chat_reqs, compact_reqs, bodies, server) =
        spawn_context_mock_server(ChatBehavior::AlwaysSucceed, 200).await;
    let middle_long = "DROP_ME_OLD_TURN ".repeat(120);
    let (handle, mut rx, _store, conv_id) = setup_engine_with_history(
        base_url,
        AutoContextMode::DropOldest,
        vec![
            ("system", "KEEP_SYSTEM_PROMPT"),
            ("user", "KEEP_FIRST_USER"),
            ("assistant", &middle_long),
            ("user", &middle_long),
        ],
        true,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "KEEP_LATEST_USER".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();

    let mut trimmed = None;
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamContextTrimmed {
            conversation_id,
            dropped_count,
            ..
        } if conversation_id == conv_id => {
            trimmed = Some(dropped_count);
            None
        }
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;

    assert!(
        trimmed.unwrap_or(0) >= 2,
        "expected dropped turns, got {trimmed:?}"
    );
    assert_eq!(compact_reqs.load(Ordering::SeqCst), 0);
    let seen = bodies.lock().await;
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("KEEP_SYSTEM_PROMPT"));
    assert!(seen[0].contains("KEEP_FIRST_USER"));
    assert!(seen[0].contains("KEEP_LATEST_USER"));
    assert!(!seen[0].contains("DROP_ME_OLD_TURN"));
    server.abort();
    handle.shutdown();
}

#[tokio::test]
async fn auto_compact_in_turn_chunks_over_context_history_via_map_reduce() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let map_reqs = Arc::new(AtomicUsize::new(0));
    let reduce_reqs = Arc::new(AtomicUsize::new(0));
    let rejected_oversized = Arc::new(AtomicUsize::new(0));
    let chat_reqs = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));

    let map_c = map_reqs.clone();
    let reduce_c = reduce_reqs.clone();
    let rej_c = rejected_oversized.clone();
    let chat_c = chat_reqs.clone();
    let bodies_c = bodies.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let map_c = map_c.clone();
            let reduce_c = reduce_c.clone();
            let rej_c = rej_c.clone();
            let chat_c = chat_c.clone();
            let bodies_c = bodies_c.clone();
            tokio::spawn(async move {
                let (headers, body) = read_http_body(&mut stream).await;
                let request_line = headers.lines().next().unwrap_or("");
                if request_line.starts_with("GET ") && request_line.contains("/models") {
                    let json = serde_json::json!({
                        "data": [{
                            "id": "ctx-test",
                            "object": "model",
                            "context_length": 4_096,
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                        json.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
                if body.contains("partial conversation summaries") {
                    reduce_c.fetch_add(1, Ordering::SeqCst);
                    write_sse_reply(&mut stream, "Merged chunked summary ok.").await;
                    return;
                }
                if body.contains("earlier conversation turns") {
                    if body.len() > 9_000 {
                        rej_c.fetch_add(1, Ordering::SeqCst);
                        let json = r#"{"error":{"message":"This model's maximum context length is 4096 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                            json.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }
                    map_c.fetch_add(1, Ordering::SeqCst);
                    write_sse_reply(&mut stream, "Chunk summary ok.").await;
                    return;
                }
                chat_c.fetch_add(1, Ordering::SeqCst);
                bodies_c.lock().await.push(body);
                write_sse_reply(&mut stream, "Final reply after chunked compact.").await;
            });
        }
    });

    let big_turn = "chunked detail word ".repeat(350);
    let (handle, mut rx, _store, conv_id) = setup_engine_with_history(
        format!("http://{addr}/v1"),
        AutoContextMode::AutoCompact,
        vec![
            ("user", &big_turn),
            ("assistant", &big_turn),
            ("user", &big_turn),
            ("assistant", &big_turn),
        ],
        true,
    )
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Question after huge history.".into(),
            attachments: vec![],
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "ctx-test".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::StreamError { error, .. } => panic!("unexpected StreamError: {error}"),
        _ => None,
    })
    .await;

    assert!(
        map_reqs.load(Ordering::SeqCst) >= 2,
        "expected multi-chunk map requests, got {} (rejected={})",
        map_reqs.load(Ordering::SeqCst),
        rejected_oversized.load(Ordering::SeqCst)
    );
    assert!(
        reduce_reqs.load(Ordering::SeqCst) >= 1,
        "expected reduce request to combine partial summaries"
    );
    assert_eq!(chat_reqs.load(Ordering::SeqCst), 1);
    let seen = bodies.lock().await;
    assert!(seen[0].contains("Merged chunked summary ok."));
    assert!(seen[0].contains("Question after huge history."));
    server.abort();
    handle.shutdown();
}
