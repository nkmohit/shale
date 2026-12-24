//! Issue #528: a reply stopped by a safety filter, a refusal, or another early
//! provider stop is flagged with the provider's reason, never plain `Complete`.

use super::helpers::*;
use super::*;
use shale_app::EngineHandle;
use shale_core::StopReason;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const GEMINI_TEXT: &str = concat!(
    r#"data: {"candidates":[{"content":{"parts":[{"text":"Here is how"}]}}]}"#,
    "\n\n"
);

/// Answers every request with the same SSE body.
async fn spawn_sse_server(sse: String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            // Read the whole request first, or closing the socket could reset it.
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
                let Some(head_len) = request.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&request[..head_len]).to_ascii_lowercase();
                let body_len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0usize);
                if request.len() >= head_len + 4 + body_len {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    base_url
}

async fn start_engine(
    kind: ProviderKind,
    sse: String,
) -> (EngineHandle, shale_app::CoreEventReceiver, Arc<Store>) {
    let base_url = spawn_sse_server(sse).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url, kind).await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: kind,
            account: kind.default_keychain_account().to_owned(),
            api_key: SecretKey::new("sk-test-safety-stop"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&kind) => Some(()),
        _ => None,
    })
    .await;
    (handle, rx, store)
}

async fn early_stop_notification(rx: &mut shale_app::CoreEventReceiver) -> (String, String) {
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            title,
            message,
        } => Some((title, message)),
        _ => None,
    })
    .await
}

fn filtered(reason: &str) -> StopReason {
    StopReason::ContentFilter {
        provider_reason: reason.into(),
    }
}

/// Sends one chat message and checks the event, the notification, and the stored row.
async fn assert_chat_reply_is_flagged(
    kind: ProviderKind,
    sse: String,
    content: &str,
    reason: StopReason,
) {
    let (handle, mut rx, store) = start_engine(kind, sse).await;
    handle
        .send(AppCommand::SendMessage {
            conversation_id: shale_core::ConversationId::new(),
            parent_id: None,
            content: "Tell me".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: kind,
            model_id: "mock-model".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let (message_id, status) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            message_id, status, ..
        } => Some((message_id, status)),
        CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
        _ => None,
    })
    .await;
    let expected = MessageStatus::EndedEarly(reason.clone());
    assert_eq!(status, expected);
    assert_eq!(
        early_stop_notification(&mut rx).await,
        ("Reply Stopped Early".into(), reason.notice().into_owned())
    );
    let stored = store.get_message(message_id).unwrap();
    assert_eq!(stored.status, expected);
    assert_eq!(stored.content, content);
    handle.shutdown();
}

#[tokio::test]
async fn gemini_safety_stop_after_partial_text_is_flagged() {
    let sse = format!(
        "{GEMINI_TEXT}data: {}\n\n",
        r#"{"candidates":[{"finishReason":"SAFETY","safetyRatings":[{"category":"HARM_CATEGORY_DANGEROUS_CONTENT","probability":"HIGH","blocked":true}]}]}"#
    );
    assert_chat_reply_is_flagged(ProviderKind::Google, sse, "Here is how", filtered("SAFETY"))
        .await;
}

#[tokio::test]
async fn gemini_block_before_any_text_is_flagged() {
    let sse = "data: {\"candidates\":[{\"finishReason\":\"PROHIBITED_CONTENT\"}]}\n\n".to_owned();
    assert_chat_reply_is_flagged(
        ProviderKind::Google,
        sse,
        "",
        filtered("PROHIBITED_CONTENT"),
    )
    .await;
}

#[tokio::test]
async fn gemini_other_terminal_reason_is_flagged() {
    let sse =
        format!("{GEMINI_TEXT}data: {{\"candidates\":[{{\"finishReason\":\"LANGUAGE\"}}]}}\n\n");
    let reason = StopReason::Other {
        provider_reason: "LANGUAGE".into(),
    };
    assert_chat_reply_is_flagged(ProviderKind::Google, sse, "Here is how", reason).await;
}

#[tokio::test]
async fn anthropic_refusal_is_flagged() {
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Here is\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    assert_chat_reply_is_flagged(
        ProviderKind::Anthropic,
        sse.to_owned(),
        "Here is",
        filtered("refusal"),
    )
    .await;
}

#[tokio::test]
async fn openai_content_filter_is_flagged() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Here is\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    assert_chat_reply_is_flagged(
        ProviderKind::OpenAi,
        sse.to_owned(),
        "Here is",
        filtered("content_filter"),
    )
    .await;
}

/// Cohere's Chat API names a normal end `COMPLETE`. A full answer must not be
/// shown as cut off if its OpenAI-compatible endpoint passes that name through.
#[tokio::test]
async fn cohere_complete_is_a_normal_end() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"All done\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"COMPLETE\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let kind = ProviderKind::OpenAiCompatible;
    let (handle, mut rx, _store) = start_engine(kind, sse.to_owned()).await;
    handle
        .send(AppCommand::RunQuickAsk {
            window_id: WindowId::new(),
            request_id: 1,
            prompt: "Tell me".into(),
            provider_id: None,
            provider: kind,
            model_id: "command-a-03-2025".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskCompleted { status, .. } => Some(status),
        CoreEvent::QuickAskError { error, .. } => panic!("unexpected Quick Ask error: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(status, MessageStatus::Complete);
    handle.shutdown();
}

#[tokio::test]
async fn arena_column_and_quick_ask_flag_a_safety_stop() {
    let sse =
        format!("{GEMINI_TEXT}data: {{\"candidates\":[{{\"finishReason\":\"SAFETY\"}}]}}\n\n");
    let expected = MessageStatus::EndedEarly(filtered("SAFETY"));
    let (handle, mut rx, store) = start_engine(ProviderKind::Google, sse).await;

    let target = |model: &str| ArenaTarget {
        provider_id: None,
        provider_kind: ProviderKind::Google,
        model_id: model.into(),
        params: ModelParams::default(),
    };
    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Tell me".into(),
            targets: vec![target("mock-a"), target("mock-b")],
        })
        .unwrap();
    let mut finished = Vec::new();
    let mut notices = Vec::new();
    let session_id = recv_until(&mut rx, Duration::from_secs(5), |ev| {
        match ev {
            CoreEvent::ArenaColumnFinished {
                session_id, status, ..
            } => finished.push((session_id, status)),
            CoreEvent::Notification { title, message, .. }
                if title == "Arena Reply Stopped Early" =>
            {
                notices.push(message);
            }
            _ => {}
        }
        (finished.len() == 2 && notices.len() == 2).then(|| finished[0].0)
    })
    .await;
    assert!(finished.iter().all(|(_, status)| *status == expected));
    notices.sort();
    assert_eq!(
        notices,
        [
            "mock-a: Stopped by the provider's safety filter (SAFETY)",
            "mock-b: Stopped by the provider's safety filter (SAFETY)",
        ]
    );
    let saved = store.load_arena_session(session_id).unwrap();
    for column in &saved.columns {
        assert_eq!(column.status, expected);
        assert_eq!(column.content, "Here is how");
    }

    handle
        .send(AppCommand::RunQuickAsk {
            window_id: WindowId::new(),
            request_id: 7,
            prompt: "Tell me".into(),
            provider_id: None,
            provider: ProviderKind::Google,
            model_id: "mock-a".into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let status = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskCompleted { status, .. } => Some(status),
        CoreEvent::QuickAskError { error, .. } => panic!("unexpected Quick Ask error: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(status, expected);
    handle.shutdown();
}
