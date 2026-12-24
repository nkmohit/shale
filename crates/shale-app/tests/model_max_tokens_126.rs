//! End-to-end engine regression tests for issue #126:
//! `AppCommand::RefreshModels` stores discovered `ModelInfo.max_output_tokens`
//! in `AppState::model_catalog_by_provider`, and subsequent `AppCommand::SendMessage`
//! turns propagate that discovered ceiling into `ChatRequest` even though
//! `resolve_provider_client` constructs a fresh provider client on every turn.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, CoreEvent, MessageStatus, ModelParams, ProviderConfig, ProviderKind, SecretKey,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

async fn recv_until<F, T>(rx: &mut CoreEventReceiver, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(CoreEvent) -> Option<T>,
{
    tokio::time::timeout(timeout, async {
        loop {
            let ev = rx.recv().await.expect("engine event channel closed");
            if let Some(val) = pred(ev) {
                return val;
            }
        }
    })
    .await
    .expect("timed out waiting for expected CoreEvent")
}

fn test_engine_config() -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 3,
        coalesce_window: Duration::from_millis(5),
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    }
}

async fn wait_bootstrap(rx: &mut CoreEventReceiver) {
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not complete in time");
}

async fn read_http_request(socket: &mut TcpStream) -> (String, Value) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.expect("read http headers");
        assert!(n > 0, "unexpected EOF reading HTTP request");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let request_line = headers_str.lines().next().unwrap_or_default().to_string();
    let content_length = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = socket.read(&mut tmp).await.expect("read http body");
        assert!(n > 0, "unexpected EOF reading HTTP body");
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = if content_length == 0 {
        Value::Null
    } else {
        serde_json::from_slice(&buf[header_end..header_end + content_length])
            .expect("valid JSON body")
    };
    (request_line, body)
}

async fn write_http_response(socket: &mut TcpStream, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    socket
        .write_all(resp.as_bytes())
        .await
        .expect("write HTTP response");
}

#[tokio::test]
async fn refresh_models_discovered_max_output_propagates_to_send_message_requests() {
    let captured_messages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_messages);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local_addr");

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let captured = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let (req_line, body) = read_http_request(&mut socket).await;
                if req_line.starts_with("GET /v1/models") {
                    let models_body = json!({
                        "data": [
                            {
                                "id": "claude-custom-discovered",
                                "display_name": "Claude Custom Discovered",
                                "max_input_tokens": 500_000,
                                "max_tokens": 96_000
                            }
                        ],
                        "has_more": false
                    })
                    .to_string();
                    write_http_response(&mut socket, "application/json", &models_body).await;
                } else if req_line.starts_with("POST /v1/messages") {
                    captured.lock().await.push(body);
                    let sse = concat!(
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hello\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    );
                    write_http_response(&mut socket, "text/event-stream", sse).await;
                }
            });
        }
    });

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = ProviderConfig::for_kind(ProviderKind::Anthropic);
    let base_url = format!("http://{addr}/v1");
    cfg.base_url = base_url.clone();
    cfg.enabled = true;
    let account = cfg.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .unwrap();
    let provider_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.kind == ProviderKind::Anthropic && p.base_url == base_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            account,
            api_key: SecretKey::new("sk-ant-engine-126"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::Anthropic) => Some(()),
        _ => None,
    })
    .await;

    // Step 1: RefreshModels populates engine's model_catalog_by_provider on one provider instance.
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
        })
        .unwrap();
    let models = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(pid),
            models,
            ..
        } if pid == provider_id => Some(models),
        _ => None,
    })
    .await;
    assert_eq!(
        models
            .iter()
            .find(|m| m.id == "claude-custom-discovered")
            .expect("discovered model")
            .max_output_tokens,
        96_000
    );

    // Step 2: SendMessage with max_tokens: None.
    // The engine builds a brand-new AnthropicProvider client for streaming, so the
    // discovered 96,000 limit MUST come from ChatRequest.discovered_max_output_tokens.
    let conv_id = shale_core::ConversationId::new();

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "test discovered limit".into(),
            attachments: Vec::new(),
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-custom-discovered".into(),
            params: ModelParams {
                max_tokens: None,
                ..ModelParams::default()
            },
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;

    // Step 3: Explicit user max_tokens still overrides the discovered limit.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "test explicit limit".into(),
            attachments: Vec::new(),
            provider_id: Some(provider_id),
            provider: ProviderKind::Anthropic,
            model_id: "claude-custom-discovered".into(),
            params: ModelParams {
                max_tokens: Some(4_096),
                ..ModelParams::default()
            },
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();

    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            status: MessageStatus::Complete,
            ..
        } if conversation_id == conv_id => Some(()),
        _ => None,
    })
    .await;

    let recorded = captured_messages.lock().await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0]["max_tokens"].as_u64(),
        Some(96_000),
        "SendMessage must propagate RefreshModels discovered max_output_tokens (96,000), not fallback 64,000"
    );
    assert_eq!(
        recorded[1]["max_tokens"].as_u64(),
        Some(4_096),
        "Explicit user max_tokens must take precedence over discovered limit"
    );
}
