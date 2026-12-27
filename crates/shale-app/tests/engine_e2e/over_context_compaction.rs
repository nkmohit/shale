//! End-to-end tests for over-context-window branch compaction (#605):
//! proactive budget-aware chunking, reactive shrink-and-retry on HTTP 400
//! prompt-too-long errors, rejection of mid-stream errors and truncated finish
//! reasons, bounded retries on unrecoverable errors, and cancellation across
//! multi-chunk runs.

use std::sync::Mutex;

use serde_json::{Value, json};
use shale_core::{AppPreferences, Conversation, ConversationId, Message, OllamaSettings, Role};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::helpers::*;
use super::*;

type RecordedPrompts = Arc<Mutex<Vec<String>>>;

async fn spawn_compaction_server<F>(
    handler: F,
) -> (String, RecordedPrompts, tokio::task::JoinHandle<()>)
where
    F: Fn(usize, &str, &Value) -> (u16, String, String) + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock compaction server");
    let base_url = format!("http://{}/v1", listener.local_addr().expect("local_addr"));
    let prompts: RecordedPrompts = Arc::default();
    let recorded = Arc::clone(&prompts);
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        let mut seq = 0usize;
        while let Ok((socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            let handler = Arc::clone(&handler);
            let idx = seq;
            seq += 1;
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut content_length = 0usize;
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
                let mut body = vec![0u8; content_length];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let prompt = json["messages"][0]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                recorded.lock().unwrap().push(prompt.clone());
                let (status, content_type, payload) = handler(idx, &prompt, &json);
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, prompts, task)
}

fn sse_reply(
    content: &str,
    finish_reason: &str,
    usage: Option<(u64, u64)>,
) -> (u16, String, String) {
    let mut sse = String::new();
    let first = json!({
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": content },
            "finish_reason": null,
        }]
    });
    sse.push_str(&format!("data: {first}\n\n"));
    let finish = json!({
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": finish_reason,
        }]
    });
    sse.push_str(&format!("data: {finish}\n\n"));
    if let Some((input, output)) = usage {
        let u = json!({
            "choices": [],
            "usage": {
                "prompt_tokens": input,
                "completion_tokens": output,
                "total_tokens": input + output,
            }
        });
        sse.push_str(&format!("data: {u}\n\n"));
    }
    sse.push_str("data: [DONE]\n\n");
    (200, "text/event-stream".to_owned(), sse)
}

fn http_400(message: &str) -> (u16, String, String) {
    let body = json!({
        "error": {
            "type": "invalid_request_error",
            "code": "context_length_exceeded",
            "message": message,
        }
    })
    .to_string();
    (400, "application/json".to_owned(), body)
}

fn seed_long_branch(
    store: &Store,
    turns: usize,
    repeat: usize,
) -> (ConversationId, Vec<shale_core::MessageId>) {
    let conv = Conversation::new("Long Branch");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    let mut parent = None;
    let mut ids = Vec::new();
    for i in 0..turns {
        let user = Message::user(
            conv_id,
            parent,
            format!(
                "Turn {i} user marker_{i}: {}",
                "architecture details and file paths ".repeat(repeat)
            ),
        );
        store.insert_message(&user).expect("insert user");
        ids.push(user.id);
        let assistant = Message::assistant(
            conv_id,
            Some(user.id),
            ProviderKind::OpenAiCompatible,
            "mock-model",
            format!(
                "Turn {i} reply decision_{i}: {}",
                "verified design constraint notes ".repeat(repeat)
            ),
            MessageStatus::Complete,
        );
        store.insert_message(&assistant).expect("insert assistant");
        ids.push(assistant.id);
        parent = Some(assistant.id);
    }
    store.set_active_leaf(conv_id, parent).expect("set leaf");
    (conv_id, ids)
}

async fn start_engine_with_provider(
    base_url: String,
) -> (shale_app::EngineHandle, CoreEventReceiver, Arc<Store>) {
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
    (handle, rx, store)
}

async fn compact_and_collect_notice(
    handle: &shale_app::EngineHandle,
    rx: &mut CoreEventReceiver,
    conv_id: ConversationId,
    provider_id: Option<shale_core::ProviderId>,
    provider: ProviderKind,
    model_id: &str,
) -> (shale_core::MessageId, NotificationLevel, String, String) {
    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: None,
            provider_id,
            provider,
            model_id: model_id.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let mut summary_id = None;
    let (level, title, message) = recv_until(rx, Duration::from_secs(15), |ev| match ev {
        CoreEvent::BranchCompacted {
            conversation_id,
            summary_message_id,
            ..
        } if conversation_id == conv_id => {
            summary_id = Some(summary_message_id);
            None
        }
        CoreEvent::BranchCompactionFailed {
            conversation_id,
            reason,
        } if conversation_id == conv_id => panic!("unexpected BranchCompactionFailed: {reason}"),
        CoreEvent::Notification {
            level,
            title,
            message,
        } if title.starts_with("Branch Compacted") => Some((level, title, message)),
        _ => None,
    })
    .await;
    (summary_id.expect("BranchCompacted"), level, title, message)
}

#[tokio::test]
async fn reactive_chunking_succeeds_when_provider_rejects_prompts_over_char_limit() {
    const LIMIT_CHARS: usize = 3_000;
    let (base_url, prompts, server) = spawn_compaction_server(|_, prompt, _| {
        if prompt.len() > LIMIT_CHARS {
            return http_400("prompt too long: exceeds limit");
        }
        if prompt.starts_with("Combine ") {
            sse_reply("Combined summary of all parts.", "stop", Some((120, 20)))
        } else {
            let tag = prompt
                .lines()
                .find_map(|l| l.split_whitespace().find(|w| w.starts_with("marker_")))
                .unwrap_or("chunk");
            sse_reply(
                &format!("Partial summary ({tag})."),
                "stop",
                Some((100, 15)),
            )
        }
    })
    .await;
    let (handle, mut rx, store) = start_engine_with_provider(base_url).await;
    let (conv_id, orig_ids) = seed_long_branch(&store, 6, 30);

    let (summary_id, level, title, _) = compact_and_collect_notice(
        &handle,
        &mut rx,
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
    )
    .await;

    assert_eq!(level, NotificationLevel::Success);
    assert_eq!(title, "Branch Compacted");
    let reloaded = store.load_tree(conv_id).unwrap();
    for id in orig_ids {
        assert!(reloaded.get(id).is_some(), "original message lost");
    }
    let summary = reloaded.get(summary_id).unwrap();
    assert_eq!(summary.role, Role::System);
    assert_eq!(summary.content, "Combined summary of all parts.");
    assert!(!summary.content.contains("Compacted Branch Summary"));

    let seen = prompts.lock().unwrap();
    assert!(
        seen.iter().any(|p| p.len() > LIMIT_CHARS),
        "first request should have triggered the 400 limit"
    );
    assert!(
        seen.iter().any(|p| p.starts_with("Combine ")),
        "expected a reduce pass combining partial summaries"
    );
    assert!(
        seen.iter()
            .filter(|p| p.starts_with("Combine "))
            .all(|p| p.len() <= LIMIT_CHARS),
        "reduce prompt must fit within the discovered limit"
    );

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn proactive_chunking_splits_known_window_without_hitting_400() {
    // Serve a minimal Ollama surface so `cached_context_window` returns 4,096.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ollama_url = format!("http://{}", listener.local_addr().unwrap());
    let ollama_prompts: RecordedPrompts = Arc::default();
    let recorded = Arc::clone(&ollama_prompts);
    let ollama_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let (path, body) = loop {
                    match socket.read(&mut buf).await {
                        Ok(n) if n > 0 => raw.extend_from_slice(&buf[..n]),
                        _ => return,
                    }
                    let Some(head_end) =
                        raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
                    else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..head_end]).to_ascii_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap_or(0));
                    if raw.len() < head_end + len {
                        continue;
                    }
                    let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                    let json: Value = serde_json::from_slice(&raw[head_end..head_end + len])
                        .unwrap_or(Value::Null);
                    break (path, json);
                };
                let answer = match path.as_str() {
                    "/api/version" => json!({ "version": "0.40.25" }),
                    "/api/tags" => json!({ "models": [{ "name": "small-ctx" }] }),
                    "/api/show" => json!({ "model_info": { "llama.context_length": 4_096 } }),
                    "/api/ps" => json!({ "models": [] }),
                    "/api/chat" => {
                        let prompt = body["messages"][0]["content"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        recorded.lock().unwrap().push(prompt.clone());
                        let content = if prompt.starts_with("Combine ") {
                            "Proactively combined summary."
                        } else {
                            "Proactive chunk summary."
                        };
                        json!({
                            "message": { "role": "assistant", "content": content },
                            "done": true,
                            "done_reason": "stop",
                            "prompt_eval_count": shale_core::estimate_tokens(&prompt),
                            "eval_count": 10,
                        })
                    }
                    _ => json!({ "done": true }),
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    let mut cfg = ProviderConfig::for_kind(ProviderKind::Ollama);
    cfg.display_name = "Mock Ollama".into();
    cfg.base_url = ollama_url;
    let card_id = cfg.id;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        matches!(ev, CoreEvent::ProvidersUpdated { providers, .. } if providers.iter().any(|p| p.id == card_id))
            .then_some(())
    })
    .await;
    let mut prefs = AppPreferences::default();
    prefs.ollama.insert(
        card_id,
        OllamaSettings {
            context_tokens: Some(4_096),
            ..OllamaSettings::default()
        },
    );
    handle
        .send(AppCommand::SavePreferences {
            preferences: prefs,
            base: None,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { preferences }
            if preferences
                .ollama
                .get(&card_id)
                .and_then(|settings| settings.context_tokens)
                == Some(4_096) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let (conv_id, _) = seed_long_branch(&store, 10, 100);
    let (summary_id, level, title, _) = compact_and_collect_notice(
        &handle,
        &mut rx,
        conv_id,
        Some(card_id),
        ProviderKind::Ollama,
        "small-ctx",
    )
    .await;

    assert_eq!(level, NotificationLevel::Success);
    assert_eq!(title, "Branch Compacted");
    assert_eq!(
        store.get_message(summary_id).unwrap().content,
        "Proactively combined summary."
    );
    let seen = ollama_prompts.lock().unwrap();
    assert!(
        seen.len() >= 3,
        "expected map + reduce requests, got {}",
        seen.len()
    );
    assert!(seen.iter().any(|p| p.starts_with("Combine ")));
    for prompt in seen.iter() {
        let est = shale_core::estimate_tokens(prompt);
        assert!(est <= 2_612, "proactive chunk exceeded 4096 budget: {est}");
    }

    handle.shutdown();
    ollama_task.abort();
}

#[tokio::test]
async fn mid_stream_error_after_partial_text_warns_instead_of_success() {
    let (base_url, _, server) = spawn_compaction_server(|_, _, _| {
        let first = json!({
            "choices": [{
                "index": 0,
                "delta": { "role": "assistant", "content": "Partial summary fragment" },
                "finish_reason": null,
            }]
        });
        let err = json!({
            "error": { "message": "upstream connection reset" }
        });
        let sse = format!("data: {first}\n\ndata: {err}\n\n");
        (200, "text/event-stream".to_owned(), sse)
    })
    .await;
    let (handle, mut rx, store) = start_engine_with_provider(base_url).await;
    let (conv_id, _) = seed_long_branch(&store, 4, 4);

    let (summary_id, level, title, message) = compact_and_collect_notice(
        &handle,
        &mut rx,
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
    )
    .await;

    assert_eq!(level, NotificationLevel::Warning);
    assert_eq!(title, "Branch Compacted Without AI Summary");
    assert!(message.contains("upstream connection reset"), "{message}");
    let content = store.get_message(summary_id).unwrap().content;
    assert!(!content.contains("Partial summary fragment"), "{content}");
    assert!(content.contains("Compacted Branch Summary"), "{content}");

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn finish_reason_length_after_text_warns_instead_of_success() {
    let (base_url, _, server) =
        spawn_compaction_server(|_, _, _| sse_reply("Truncated half summary", "length", None))
            .await;
    let (handle, mut rx, store) = start_engine_with_provider(base_url).await;
    let (conv_id, _) = seed_long_branch(&store, 4, 4);

    let (summary_id, level, title, message) = compact_and_collect_notice(
        &handle,
        &mut rx,
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
    )
    .await;

    assert_eq!(level, NotificationLevel::Warning);
    assert_eq!(title, "Branch Compacted Without AI Summary");
    assert!(message.contains("output limit"), "{message}");
    let content = store.get_message(summary_id).unwrap().content;
    assert!(!content.contains("Truncated half summary"), "{content}");
    assert!(content.contains("Compacted Branch Summary"), "{content}");

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn unrecoverable_context_length_error_bounds_retries_and_warns() {
    let (base_url, prompts, server) = spawn_compaction_server(|_, _, _| {
        http_400("This model's maximum context length is 100 tokens")
    })
    .await;
    let (handle, mut rx, store) = start_engine_with_provider(base_url).await;
    let (conv_id, _) = seed_long_branch(&store, 6, 30);

    let (summary_id, level, title, message) = compact_and_collect_notice(
        &handle,
        &mut rx,
        conv_id,
        None,
        ProviderKind::OpenAiCompatible,
        "mock-model",
    )
    .await;

    assert_eq!(level, NotificationLevel::Warning);
    assert_eq!(title, "Branch Compacted Without AI Summary");
    assert!(message.contains("maximum context length"), "{message}");
    assert!(
        store
            .get_message(summary_id)
            .unwrap()
            .content
            .contains("Compacted Branch Summary")
    );
    let attempts = prompts.lock().unwrap().len();
    assert!(
        (2..=9).contains(&attempts),
        "expected bounded shrink retries, got {attempts}"
    );

    handle.shutdown();
    server.abort();
}

#[tokio::test]
async fn stopping_during_multi_chunk_compaction_writes_no_summary() {
    let (chunk2_tx, mut chunk2_rx) = mpsc::unbounded_channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut seq = 0usize;
        while let Ok((socket, _)) = listener.accept().await {
            let chunk2_tx = chunk2_tx.clone();
            let release = Arc::clone(&release);
            let idx = seq;
            seq += 1;
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut content_length = 0usize;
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
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_length];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let (status, content_type, payload) = if idx == 0 {
                    http_400("prompt too long: exceeds limit")
                } else if idx == 1 {
                    sse_reply("First chunk summary.", "stop", Some((50, 10)))
                } else {
                    let _ = chunk2_tx.send(());
                    if let Some(rx) = release.lock().await.take() {
                        let _ = rx.await;
                    }
                    sse_reply("Second chunk summary.", "stop", Some((50, 10)))
                };
                let reason = if status == 200 { "OK" } else { "Bad Request" };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (handle, mut rx, store) = start_engine_with_provider(base_url).await;
    let (conv_id, orig_ids) = seed_long_branch(&store, 4, 20);
    let leaf_before = store.load_tree(conv_id).unwrap().conversation().active_leaf;

    handle
        .send(AppCommand::CompactBranch {
            conversation_id: conv_id,
            pivot_message_id: None,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(10), chunk2_rx.recv())
        .await
        .expect("chunk 2 should start after chunk 1 completes")
        .expect("channel open");

    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::BranchCompactionFailed {
            conversation_id, ..
        } if conversation_id == conv_id => Some(()),
        CoreEvent::BranchCompacted {
            conversation_id, ..
        } if conversation_id == conv_id => panic!("cancelled compaction must not persist summary"),
        _ => None,
    })
    .await;

    let _ = release_tx.send(());
    let reloaded = store.load_tree(conv_id).unwrap();
    assert_eq!(reloaded.conversation().active_leaf, leaf_before);
    assert_eq!(
        reloaded.all_messages().count(),
        orig_ids.len(),
        "no summary message should have been inserted"
    );

    handle.shutdown();
    server.abort();
}
