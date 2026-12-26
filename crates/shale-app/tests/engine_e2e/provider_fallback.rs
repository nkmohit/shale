//! End-to-end tests for automatic provider/model fallback (issue #653).

use super::helpers::*;
use super::*;

use shale_app::EngineHandle;
use shale_core::{
    ActivePreset, AssistantPreset, ConversationId, LOCAL_PRIVATE_PRESET_ID, PresetId, ProviderId,
    builtin_presets,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

type Events = shale_app::CoreEventReceiver;

fn start_engine() -> (EngineHandle, Events, Arc<Store>) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    (handle, rx, store)
}

async fn save_provider_card(handle: &EngineHandle, rx: &mut Events, config: ProviderConfig) {
    let id = config.id;
    let account = config.keychain_account.clone();
    let kind = config.kind;
    handle
        .send(AppCommand::SaveProviderConfig { config })
        .unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } if providers.iter().any(|p| p.id == id) => {
            Some(())
        }
        _ => None,
    })
    .await;
    if kind.requires_api_key() {
        handle
            .send(AppCommand::SaveApiKey {
                provider_id: Some(id),
                provider: kind,
                account,
                api_key: SecretKey::new("sk-test-fallback-key-1234"),
            })
            .unwrap();
        recv_until(rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::Notification { title, .. } if title == "API Key Saved" => Some(()),
            _ => None,
        })
        .await;
    }
}

async fn save_preset(handle: &EngineHandle, rx: &mut Events, preset: AssistantPreset) {
    let id = preset.id;
    handle.send(AppCommand::SavePreset { preset }).unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::PresetsUpdated { presets, .. } if presets.iter().any(|p| p.id == id) => Some(()),
        _ => None,
    })
    .await;
}

async fn spawn_raw_server(
    handler: impl Fn(usize, String) -> (String, String, String) + Send + Sync + 'static,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handler = Arc::new(handler);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits_clone);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(2048);
                let mut tmp = [0u8; 1024];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = socket.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_length
                    {
                        break;
                    }
                }
                let idx = hits.fetch_add(1, Ordering::SeqCst);
                let req = String::from_utf8_lossy(&buf).into_owned();
                let (status, content_type, body) = handler(idx, req);
                let extra_header = if status.starts_with("529")
                    || status.starts_with("429")
                    || status.starts_with("500")
                {
                    "Retry-After: 999\r\n"
                } else {
                    ""
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, hits, task)
}

fn openai_sse_reply(text: &str, prompt_tokens: u64, completion_tokens: u64) -> String {
    let chunk1 = serde_json::json!({
        "id": "chatcmpl-fb",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": { "content": text },
            "finish_reason": serde_json::Value::Null
        }]
    });
    let chunk2 = serde_json::json!({
        "id": "chatcmpl-fb",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens
        }
    });
    format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n")
}

fn provider_card(kind: ProviderKind, name: &str, base_url: String) -> ProviderConfig {
    let id = ProviderId::new();
    ProviderConfig {
        id,
        kind,
        display_name: name.into(),
        base_url,
        enabled: true,
        keychain_account: format!("test:{id}"),
    }
}

#[tokio::test]
async fn overloaded_primary_529_falls_back_and_records_fallback_model_and_cost() {
    let (primary_url, primary_hits, primary_task) = spawn_raw_server(|_, _| {
        (
            "529 Overloaded".into(),
            "application/json".into(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
        )
    })
    .await;
    let (fallback_url, fallback_hits, fallback_task) = spawn_raw_server(|_, _| {
        (
            "200 OK".into(),
            "text/event-stream".into(),
            openai_sse_reply("Answered by fallback model.", 1_000_000, 1_000_000),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::Anthropic, "Primary Anthropic", primary_url);
    let fallback = provider_card(ProviderKind::OpenAi, "Backup OpenAI", fallback_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, fallback.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "Resilient".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![(fallback.id, "gpt-4o-mini".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Hello!".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let mut saw_fallback_event = false;
    let mut saw_fallback_notice = false;
    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFallback {
            conversation_id: id,
            provider_id,
            model_id,
            fallback_from_model,
            ..
        } if id == conversation_id => {
            assert_eq!(provider_id, ProviderKind::OpenAi);
            assert_eq!(model_id, "gpt-4o-mini");
            assert_eq!(fallback_from_model, "claude-sonnet-4-20250514");
            saw_fallback_event = true;
            None
        }
        CoreEvent::Notification { message, .. }
            if message.contains("overloaded") && message.contains("gpt-4o-mini") =>
        {
            saw_fallback_notice = true;
            None
        }
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            status,
            ..
        } if id == conversation_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(message_id)
        }
        CoreEvent::StreamError { error, .. } => panic!("expected fallback success, got: {error}"),
        _ => None,
    })
    .await;

    assert!(saw_fallback_event);
    assert!(saw_fallback_notice);
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);

    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.content, "Answered by fallback model.");
    assert_eq!(saved.provider_id, Some(ProviderKind::OpenAi));
    assert_eq!(saved.model_id.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(
        saved.fallback_from_model.as_deref(),
        Some("claude-sonnet-4-20250514")
    );
    // gpt-4o-mini is $0.15/1M input + $0.60/1M output = $0.75 (unlike Sonnet's $3 + $15 = $18).
    let cost = saved.estimated_cost_usd().expect("fallback cost");
    assert!(
        (cost - 0.75).abs() < 1e-6,
        "expected gpt-4o-mini cost 0.75, got {cost}"
    );

    primary_task.abort();
    fallback_task.abort();
}

#[tokio::test]
async fn rate_limit_429_and_connection_failure_fall_back_without_duplicates() {
    // Bind and immediately drop a listener to get a guaranteed unreachable port.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unreachable_url = format!("http://{}/v1", closed.local_addr().unwrap());
    drop(closed);

    let (rate_url, rate_hits, rate_task) = spawn_raw_server(|_, _| {
        (
            "429 Too Many Requests".into(),
            "application/json".into(),
            r#"{"error":{"message":"rate limit reached"}}"#.into(),
        )
    })
    .await;
    let (ok_url, ok_hits, ok_task) = spawn_raw_server(|_, _| {
        (
            "200 OK".into(),
            "text/event-stream".into(),
            openai_sse_reply("Backup ok.", 10, 5),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::OpenAiCompatible, "Down", unreachable_url);
    let rate_limited = provider_card(ProviderKind::OpenAiCompatible, "RateLimited", rate_url);
    let backup = provider_card(ProviderKind::OpenAiCompatible, "Backup", ok_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, rate_limited.clone()).await;
    save_provider_card(&handle, &mut rx, backup.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "Dedup".into();
    preset.hotkey_slot = None;
    // Include self-reference and duplicate entries to verify loop/duplicate prevention.
    preset.fallback = vec![
        (primary.id, "primary-m".into()),
        (rate_limited.id, "rl-m".into()),
        (rate_limited.id, "rl-m".into()),
        (backup.id, "ok-m".into()),
    ];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Ping".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "primary-m".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            ..
        } if id == conversation_id => Some(message_id),
        CoreEvent::StreamError { error, .. } => panic!("unexpected error: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(rate_hits.load(Ordering::SeqCst), 1);
    assert_eq!(ok_hits.load(Ordering::SeqCst), 1);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.model_id.as_deref(), Some("ok-m"));
    assert_eq!(saved.fallback_from_model.as_deref(), Some("primary-m"));

    rate_task.abort();
    ok_task.abort();
}

#[tokio::test]
async fn failure_after_partial_content_does_not_fall_back() {
    let (primary_url, _, primary_task) = spawn_raw_server(|_, _| {
        let partial = serde_json::json!({
            "id": "chatcmpl-partial",
            "object": "chat.completion.chunk",
            "choices": [{
                "index": 0,
                "delta": { "content": "Partial answer " },
                "finish_reason": serde_json::Value::Null
            }]
        });
        let err_event = serde_json::json!({
            "error": { "code": 529, "message": "Overloaded mid-stream" }
        });
        (
            "200 OK".into(),
            "text/event-stream".into(),
            format!("data: {partial}\n\ndata: {err_event}\n\n"),
        )
    })
    .await;
    let (fallback_url, fallback_hits, fallback_task) = spawn_raw_server(|_, _| {
        (
            "200 OK".into(),
            "text/event-stream".into(),
            openai_sse_reply("Should never run", 1, 1),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::OpenAiCompatible, "Primary", primary_url);
    let fallback = provider_card(ProviderKind::OpenAiCompatible, "Fallback", fallback_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, fallback.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "NoMidStream".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![(fallback.id, "backup-m".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Write".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "primary-m".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError {
            conversation_id: id,
            message_id,
            ..
        } if id == conversation_id => Some(message_id),
        CoreEvent::StreamFallback { .. } => panic!("must not fall back after partial content"),
        CoreEvent::StreamFinished { .. } => panic!("expected StreamError after partial failure"),
        _ => None,
    })
    .await;

    assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.content, "Partial answer ");
    assert_eq!(saved.model_id.as_deref(), Some("primary-m"));
    assert_eq!(saved.fallback_from_model, None);

    primary_task.abort();
    fallback_task.abort();
}

#[tokio::test]
async fn local_only_preset_never_falls_back_to_cloud_provider() {
    let (local_url, local_hits, local_task) = spawn_raw_server(|_, _| {
        (
            "500 Internal Server Error".into(),
            "application/json".into(),
            r#"{"error":{"message":"ollama crashed"}}"#.into(),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let local_card = provider_card(ProviderKind::Ollama, "Local Ollama", local_url);
    let cloud_card = provider_card(
        ProviderKind::OpenAi,
        "Cloud OpenAI",
        "https://api.openai.com/v1".into(),
    );
    save_provider_card(&handle, &mut rx, local_card.clone()).await;
    save_provider_card(&handle, &mut rx, cloud_card.clone()).await;

    let mut local_preset = builtin_presets()
        .into_iter()
        .find(|p| p.id == LOCAL_PRIVATE_PRESET_ID)
        .expect("Local Private preset");
    local_preset.fallback = vec![(cloud_card.id, "gpt-4.1".into())];
    save_preset(&handle, &mut rx, local_preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Private secret".into(),
            attachments: Vec::new(),
            provider_id: Some(local_card.id),
            provider: ProviderKind::Ollama,
            model_id: "llama3.3:70b".into(),
            params: ModelParams {
                local_only: true,
                ..ModelParams::default()
            },
            use_knowledge: false,
            preset_id: ActivePreset::Id(local_preset.id),
        })
        .unwrap();

    let mut saw_privacy_block = false;
    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Cloud Fallback Blocked" => {
            saw_privacy_block = true;
            None
        }
        CoreEvent::StreamFallback { .. } => {
            panic!("local-only preset must never switch to cloud fallback")
        }
        CoreEvent::StreamError {
            conversation_id: id,
            message_id,
            error,
            ..
        } if id == conversation_id => {
            assert!(
                error.contains("blocked by local-only privacy"),
                "expected privacy block detail in error, got: {error}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    assert!(saw_privacy_block);
    assert_eq!(local_hits.load(Ordering::SeqCst), 1);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.provider_id, Some(ProviderKind::Ollama));
    assert_eq!(saved.model_id.as_deref(), Some("llama3.3:70b"));
    assert_eq!(saved.fallback_from_model, None);

    local_task.abort();
}

#[tokio::test]
async fn cancelled_primary_does_not_fall_back() {
    let (primary_entered_tx, primary_entered_rx) = tokio::sync::oneshot::channel();
    let entered = Arc::new(tokio::sync::Mutex::new(Some(primary_entered_tx)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let primary_task = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        if let Some(tx) = entered.lock().await.take() {
            let _ = tx.send(());
        }
        // Hold the connection open until the client cancels.
        let mut buf = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buf)).await;
        let _ = tokio::time::sleep(Duration::from_secs(10)).await;
    });

    let (fallback_url, fallback_hits, fallback_task) = spawn_raw_server(|_, _| {
        (
            "200 OK".into(),
            "text/event-stream".into(),
            openai_sse_reply("Should never run", 1, 1),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::OpenAiCompatible, "SlowPrimary", primary_url);
    let fallback = provider_card(ProviderKind::OpenAiCompatible, "Fallback", fallback_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, fallback.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "CancelTest".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![(fallback.id, "backup-m".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Wait".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "primary-m".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), primary_entered_rx)
        .await
        .expect("primary should receive request")
        .expect("primary task should not drop sender");
    handle
        .send(AppCommand::StopGeneration {
            conversation_id,
            message_id: None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            status,
            ..
        } if id == conversation_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(message_id)
        }
        CoreEvent::StreamFallback { .. } => panic!("cancelled turn must never fall back"),
        CoreEvent::StreamError { error, .. } => panic!("expected Cancelled, got error: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.status, MessageStatus::Cancelled);
    assert_eq!(saved.fallback_from_model, None);

    primary_task.abort();
    fallback_task.abort();
}

#[tokio::test]
async fn cancelling_while_waiting_on_fallback_restores_primary_metadata() {
    let (primary_url, primary_hits, primary_task) = spawn_raw_server(|_, _| {
        (
            "529 Overloaded".into(),
            "application/json".into(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
        )
    })
    .await;

    let (fb_entered_tx, fb_entered_rx) = tokio::sync::oneshot::channel();
    let fb_entered = Arc::new(tokio::sync::Mutex::new(Some(fb_entered_tx)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fallback_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let fallback_task = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        if let Some(tx) = fb_entered.lock().await.take() {
            let _ = tx.send(());
        }
        // Hold the fallback connection open before sending any output so Cancel lands mid-wait.
        let mut buf = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buf)).await;
        let _ = tokio::time::sleep(Duration::from_secs(10)).await;
    });

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::Anthropic, "Primary Anthropic", primary_url);
    let fallback = provider_card(ProviderKind::OpenAi, "Slow Backup OpenAI", fallback_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, fallback.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "CancelFallback".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![(fallback.id, "gpt-4o-mini".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Hold on".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), fb_entered_rx)
        .await
        .expect("fallback should receive request")
        .expect("fallback sender must not drop");
    handle
        .send(AppCommand::StopGeneration {
            conversation_id,
            message_id: None,
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            status,
            ..
        } if id == conversation_id => {
            assert_eq!(status, MessageStatus::Cancelled);
            Some(message_id)
        }
        CoreEvent::StreamFallback { .. } => {
            panic!("pre-output cancelled fallback must not emit StreamFallback")
        }
        CoreEvent::StreamError { error, .. } => panic!("expected Cancelled, got error: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.status, MessageStatus::Cancelled);
    assert_eq!(saved.provider_id, Some(ProviderKind::Anthropic));
    assert_eq!(saved.model_id.as_deref(), Some("claude-sonnet-4-20250514"));
    assert_eq!(saved.fallback_from_model, None);
    let expected_primary_pricing = primary.reply_pricing("claude-sonnet-4-20250514", &[]);
    assert_eq!(saved.pricing, expected_primary_pricing);

    primary_task.abort();
    fallback_task.abort();
}

#[tokio::test]
async fn context_too_long_stops_on_primary_but_continues_from_fallback() {
    // 1. Primary returning ContextLength must NOT fall back.
    let (ctx_url, ctx_hits, ctx_task) = spawn_raw_server(|_, _| {
        (
            "400 Bad Request".into(),
            "application/json".into(),
            r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#.into(),
        )
    })
    .await;
    let (primary_529_url, primary_529_hits, primary_529_task) = spawn_raw_server(|_, _| {
        (
            "529 Overloaded".into(),
            "application/json".into(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
        )
    })
    .await;
    let (ok_url, ok_hits, ok_task) = spawn_raw_server(|_, _| {
        (
            "200 OK".into(),
            "text/event-stream".into(),
            openai_sse_reply("Answered by second fallback.", 10, 5),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let ctx_card = provider_card(ProviderKind::OpenAiCompatible, "SmallWindow", ctx_url);
    let p529_card = provider_card(ProviderKind::Anthropic, "BusyPrimary", primary_529_url);
    let ok_card = provider_card(ProviderKind::OpenAiCompatible, "LargeWindow", ok_url);
    save_provider_card(&handle, &mut rx, ctx_card.clone()).await;
    save_provider_card(&handle, &mut rx, p529_card.clone()).await;
    save_provider_card(&handle, &mut rx, ok_card.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "CtxFallback".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![
        (ctx_card.id, "small-m".into()),
        (ok_card.id, "large-m".into()),
    ];
    save_preset(&handle, &mut rx, preset.clone()).await;

    // Primary ContextLength stops without touching fallback.
    let conv_primary = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_primary,
            parent_id: None,
            content: "Too big".into(),
            attachments: Vec::new(),
            provider_id: Some(ctx_card.id),
            provider: ProviderKind::OpenAiCompatible,
            model_id: "small-m".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError {
            conversation_id: id,
            ..
        } if id == conv_primary => Some(()),
        CoreEvent::StreamFallback {
            conversation_id: id,
            ..
        } if id == conv_primary => panic!("primary ContextLength must not fall back"),
        _ => None,
    })
    .await;
    assert_eq!(ctx_hits.load(Ordering::SeqCst), 1);
    assert_eq!(ok_hits.load(Ordering::SeqCst), 0);

    // Primary 529 -> fallback #1 ContextLength -> fallback #2 succeeds.
    let conv_fb = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_fb,
            parent_id: None,
            content: "Try backups".into(),
            attachments: Vec::new(),
            provider_id: Some(p529_card.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            message_id,
            status,
            ..
        } if id == conv_fb => {
            assert_eq!(status, MessageStatus::Complete);
            Some(message_id)
        }
        CoreEvent::StreamError {
            conversation_id: id,
            error,
            ..
        } if id == conv_fb => panic!("expected fallback #2 success, got: {error}"),
        _ => None,
    })
    .await;

    assert_eq!(primary_529_hits.load(Ordering::SeqCst), 1);
    assert_eq!(ctx_hits.load(Ordering::SeqCst), 2);
    assert_eq!(ok_hits.load(Ordering::SeqCst), 1);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.model_id.as_deref(), Some("large-m"));
    assert_eq!(
        saved.fallback_from_model.as_deref(),
        Some("claude-sonnet-4-20250514")
    );

    ctx_task.abort();
    primary_529_task.abort();
    ok_task.abort();
}

#[tokio::test]
async fn exhausted_fallbacks_restore_primary_error_kind() {
    let (primary_url, _, primary_task) = spawn_raw_server(|_, _| {
        (
            "529 Overloaded".into(),
            "application/json".into(),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
        )
    })
    .await;
    let (auth_url, _, auth_task) = spawn_raw_server(|_, _| {
        (
            "401 Unauthorized".into(),
            "application/json".into(),
            r#"{"error":{"message":"invalid api key"}}"#.into(),
        )
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let primary = provider_card(ProviderKind::Anthropic, "BusyPrimary", primary_url);
    let fallback = provider_card(ProviderKind::OpenAi, "BadAuthBackup", auth_url);
    save_provider_card(&handle, &mut rx, primary.clone()).await;
    save_provider_card(&handle, &mut rx, fallback.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "Exhausted".into();
    preset.hotkey_slot = None;
    preset.fallback = vec![(fallback.id, "gpt-4o-mini".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Hello".into(),
            attachments: Vec::new(),
            provider_id: Some(primary.id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-sonnet-4-20250514".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamError {
            conversation_id: id,
            message_id,
            error_kind,
            ..
        } if id == conversation_id => {
            assert!(
                matches!(
                    error_kind,
                    Some(shale_core::StreamErrorKind::Overloaded { .. })
                ),
                "expected primary Overloaded error_kind, got {error_kind:?}"
            );
            Some(message_id)
        }
        _ => None,
    })
    .await;

    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.provider_id, Some(ProviderKind::Anthropic));
    assert_eq!(saved.model_id.as_deref(), Some("claude-sonnet-4-20250514"));
    assert_eq!(saved.fallback_from_model, None);
    assert!(
        matches!(
            saved.error_kind,
            Some(shale_core::StreamErrorKind::Overloaded { .. })
        ),
        "expected persisted primary Overloaded error_kind, got {:?}",
        saved.error_kind
    );

    primary_task.abort();
    auth_task.abort();
}

#[tokio::test]
async fn local_bound_chat_blocks_hosted_fallback_for_regular_preset() {
    let chat_hits = Arc::new(AtomicUsize::new(0));
    let chat_hits_srv = Arc::clone(&chat_hits);
    let (local_url, _local_hits, local_task) = spawn_raw_server(move |_, req| {
        if !req.contains("POST ") || req.contains("/api/show") || !req.contains("/api/chat") {
            return (
                "404 Not Found".into(),
                "application/json".into(),
                r#"{"error":"not found"}"#.into(),
            );
        }
        let chat_idx = chat_hits_srv.fetch_add(1, Ordering::SeqCst);
        if chat_idx == 0 {
            (
                "200 OK".into(),
                "application/x-ndjson".into(),
                "{\"model\":\"llama3.3:70b\",\"message\":{\"role\":\"assistant\",\"content\":\"Local first turn.\"},\"done\":true}\n".into(),
            )
        } else {
            (
                "500 Internal Server Error".into(),
                "application/json".into(),
                r#"{"error":{"message":"ollama crashed on second turn"}}"#.into(),
            )
        }
    })
    .await;

    let (handle, mut rx, store) = start_engine();
    wait_bootstrap(&mut rx).await;

    let local_card = provider_card(ProviderKind::Ollama, "Local Ollama", local_url);
    let cloud_card = provider_card(
        ProviderKind::OpenAi,
        "Cloud OpenAI",
        "https://api.openai.com/v1".into(),
    );
    save_provider_card(&handle, &mut rx, local_card.clone()).await;
    save_provider_card(&handle, &mut rx, cloud_card.clone()).await;

    let mut preset = builtin_presets().remove(0);
    preset.id = PresetId::new();
    preset.name = "RegularWithCloudBackup".into();
    preset.hotkey_slot = None;
    preset.default_params.local_only = false;
    preset.fallback = vec![(cloud_card.id, "gpt-4.1".into())];
    save_preset(&handle, &mut rx, preset.clone()).await;

    let conversation_id = ConversationId::new();
    // First turn succeeds locally, binding the conversation to EndpointClass::Local.
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "First local turn".into(),
            attachments: Vec::new(),
            provider_id: Some(local_card.id),
            provider: ProviderKind::Ollama,
            model_id: "llama3.3:70b".into(),
            params: ModelParams {
                local_only: false,
                ..ModelParams::default()
            },
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: id,
            status,
            ..
        } if id == conversation_id => {
            assert_eq!(status, MessageStatus::Complete);
            Some(())
        }
        CoreEvent::StreamError { error, .. } => panic!("turn 1 failed: {error}"),
        _ => None,
    })
    .await;

    // Second turn fails locally; non-local-only preset must still block hosted fallback.
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: "Second turn".into(),
            attachments: Vec::new(),
            provider_id: Some(local_card.id),
            provider: ProviderKind::Ollama,
            model_id: "llama3.3:70b".into(),
            params: ModelParams {
                local_only: false,
                ..ModelParams::default()
            },
            use_knowledge: false,
            preset_id: ActivePreset::Id(preset.id),
        })
        .unwrap();

    let mut saw_privacy_block = false;
    let message_id = recv_until(&mut rx, Duration::from_secs(10), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "Cloud Fallback Blocked" => {
            saw_privacy_block = true;
            None
        }
        CoreEvent::StreamFallback { .. } => {
            panic!("local-bound chat must never fall back to hosted provider")
        }
        CoreEvent::StreamError {
            conversation_id: id,
            message_id,
            ..
        } if id == conversation_id => Some(message_id),
        _ => None,
    })
    .await;

    assert!(saw_privacy_block);
    assert_eq!(chat_hits.load(Ordering::SeqCst), 2);
    let saved = store.get_message(message_id).unwrap();
    assert_eq!(saved.provider_id, Some(ProviderKind::Ollama));
    assert_eq!(saved.model_id.as_deref(), Some("llama3.3:70b"));
    assert_eq!(saved.fallback_from_model, None);

    local_task.abort();
}
