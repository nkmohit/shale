//! End-to-end regression tests for issue #517: a chat turn is priced with
//! OpenRouter's live per-model price, that cost is stored on the message, and
//! later price changes do not alter it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shale_app::{EngineConfig, EngineHandle, ShaleEngine};
use shale_core::{
    AppCommand, ConversationId, CoreEvent, CostPeriod, MessageStatus, ModelParams, ProviderConfig,
    ProviderId, ProviderKind, SecretKey, SpendScope,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// Listed by the mock OpenRouter API but absent from the built-in price table.
const LIVE_ONLY_MODEL: &str = "acme/live-only-1";
/// Present in the built-in price table at a different price.
const REPRICED_MODEL: &str = "openai/gpt-4o";

async fn recv_until<F, T>(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    timeout: Duration,
    mut pred: F,
) -> T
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

async fn wait_bootstrap(rx: &mut mpsc::UnboundedReceiver<CoreEvent>) {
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

type Events = mpsc::UnboundedReceiver<CoreEvent>;

/// Mock OpenRouter API. Both models cost `usd_per_million` for input and
/// output, and every reply uses 1M input and 1M output tokens.
async fn spawn_openrouter_mock(usd_per_million: Arc<AtomicU64>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let price = usd_per_million.load(Ordering::SeqCst) as f64 / 1e6;
            tokio::spawn(async move {
                let (request_line, _) = read_http_request(&mut socket).await;
                if request_line.starts_with("GET") {
                    let pricing =
                        json!({"prompt": price.to_string(), "completion": price.to_string()});
                    let models = json!({"data": [
                        {"id": LIVE_ONLY_MODEL, "context_length": 128_000, "pricing": pricing},
                        {"id": REPRICED_MODEL, "context_length": 128_000, "pricing": pricing},
                    ]});
                    write_http_response(&mut socket, "application/json", &models.to_string()).await;
                } else {
                    let sse = concat!(
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000000,\"completion_tokens\":1000000}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    write_http_response(&mut socket, "text/event-stream", sse).await;
                }
            });
        }
    });
    format!("http://{addr}/api/v1")
}

async fn refresh_models(handle: &EngineHandle, rx: &mut Events, provider_id: ProviderId) {
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenRouter,
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(id),
            ..
        } if id == provider_id => Some(()),
        _ => None,
    })
    .await;
}

/// Starts an engine whose OpenRouter provider points at `base_url`, with the
/// live model listing already fetched.
async fn start_engine(base_url: &str) -> (EngineHandle, Events, Arc<Store>, ProviderId) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut config = ProviderConfig::for_kind(ProviderKind::OpenRouter);
    config.base_url = base_url.to_owned();
    config.enabled = true;
    let account = config.keychain_account.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config })
        .unwrap();
    let provider_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.kind == ProviderKind::OpenRouter && p.base_url == base_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenRouter,
            account,
            api_key: SecretKey::new("sk-or-test-517"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenRouter) => Some(()),
        _ => None,
    })
    .await;
    refresh_models(&handle, &mut rx, provider_id).await;
    (handle, rx, store, provider_id)
}

#[tokio::test]
async fn chat_turns_keep_the_live_openrouter_price_they_were_billed_at() {
    let usd_per_million = Arc::new(AtomicU64::new(2));
    let base_url = spawn_openrouter_mock(Arc::clone(&usd_per_million)).await;
    let (handle, mut rx, store, provider_id) = start_engine(&base_url).await;
    // The first $4 turn passes the 50% warning of a $5 budget.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 5.0,
            warning_pct: Some(50.0),
            confirm_over_budget: Some(false),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::PreferencesLoaded { .. } => Some(()),
        _ => None,
    })
    .await;

    for (turn, model) in [LIVE_ONLY_MODEL, REPRICED_MODEL].into_iter().enumerate() {
        let conv_id = ConversationId::new();
        handle
            .send(AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id: None,
                content: "price this".into(),
                attachments: Vec::new(),
                provider_id: Some(provider_id),
                provider: ProviderKind::OpenRouter,
                model_id: model.into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
        let (message_id, cost_usd) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                cost_usd,
                status: MessageStatus::Complete,
                ..
            } if conversation_id == conv_id => Some((message_id, cost_usd)),
            _ => None,
        })
        .await;
        assert!(
            (cost_usd.expect("live cost") - 4.0).abs() < 1e-9,
            "{model}: {cost_usd:?}"
        );
        assert_eq!(store.get_message(message_id).unwrap().cost_usd, cost_usd);

        if turn == 0 {
            let spend = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    current_spend_usd,
                    ..
                } => Some(current_spend_usd),
                _ => None,
            })
            .await;
            assert!((spend - 4.0).abs() < 1e-9, "budget spend={spend}");
        }
    }

    // Raise the live price, then recompute from the database: past turns keep
    // the cost they were billed at.
    usd_per_million.store(50, Ordering::SeqCst);
    refresh_models(&handle, &mut rx, provider_id).await;
    handle
        .send(AppCommand::RequestCostSummary {
            period: CostPeriod::AllTime,
        })
        .unwrap();
    let summary = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::CostSummaryUpdated {
            period: CostPeriod::AllTime,
            summary,
            ..
        } => Some(summary),
        _ => None,
    })
    .await;
    for model in [LIVE_ONLY_MODEL, REPRICED_MODEL] {
        let row = summary
            .by_model
            .iter()
            .find(|r| r.model_id == model)
            .unwrap_or_else(|| panic!("missing {model}"));
        assert_eq!(row.unpriced_requests, 0, "{model}");
        assert!(
            (row.cost_usd - 4.0).abs() < 1e-9,
            "{model}: {}",
            row.cost_usd
        );
    }
    handle.shutdown();
}

#[tokio::test]
async fn promoted_quick_ask_answer_keeps_its_live_cost() {
    let base_url = spawn_openrouter_mock(Arc::new(AtomicU64::new(2))).await;
    let (handle, mut rx, _store, provider_id) = start_engine(&base_url).await;
    handle
        .send(AppCommand::RunQuickAsk {
            request_id: 7,
            prompt: "price this".into(),
            provider_id: Some(provider_id),
            provider: ProviderKind::OpenRouter,
            model_id: LIVE_ONLY_MODEL.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let (usage, cost_usd, latency) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskCompleted {
            request_id: 7,
            usage,
            cost_usd,
            latency,
            status: MessageStatus::Complete,
        } => Some((usage, cost_usd, latency)),
        _ => None,
    })
    .await;
    assert!((cost_usd.expect("live cost") - 4.0).abs() < 1e-9);

    handle
        .send(AppCommand::PromoteQuickAsk {
            prompt: "price this".into(),
            response: "hi".into(),
            provider: ProviderKind::OpenRouter,
            model_id: LIVE_ONLY_MODEL.into(),
            usage,
            cost_usd,
            latency,
        })
        .unwrap();
    let tree = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.len() == 2 => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(tree.active_path_usage_and_cost().1, 4.0);
    handle.shutdown();
}
