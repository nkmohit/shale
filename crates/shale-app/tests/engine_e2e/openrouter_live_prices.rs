//! Replies through OpenRouter keep the price that its model list had when they were made (#517).

use std::sync::atomic::AtomicU64;

use serde_json::json;
use shale_core::{ConversationId, ProviderId, SpendScope};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::helpers::*;
use super::*;

/// Listed by the mock but missing from the built-in price table.
const LIVE_ONLY_MODEL: &str = "acme/live-only-1";
/// In the built-in price table at another price.
const REPRICED_MODEL: &str = "openai/gpt-4o";
/// In the built-in price table, but listed without a fixed price.
const UNPRICED_MODEL: &str = "openai/gpt-4.1";

type Events = CoreEventReceiver;

/// Serves a model list and replies of 1M input and 1M output tokens. Priced models cost
/// `usd_per_million` for input and for output.
async fn spawn_openrouter_mock(usd_per_million: Arc<AtomicU64>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind OpenRouter mock");
    let address = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let price = usd_per_million.load(Ordering::SeqCst) as f64 / 1e6;
            tokio::spawn(async move {
                // A POST is complete once its JSON body parses, a GET after its headers.
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match socket.read(&mut chunk).await {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => return,
                    }
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n")
                        && (request.starts_with(b"GET")
                            || serde_json::from_slice::<serde_json::Value>(&request[end + 4..])
                                .is_ok())
                    {
                        break;
                    }
                }
                let (content_type, body) = if request.starts_with(b"GET") {
                    let fixed =
                        json!({"prompt": price.to_string(), "completion": price.to_string()});
                    let variable = json!({"prompt": "-1", "completion": "-1"});
                    let list = json!({"data": [
                        {"id": LIVE_ONLY_MODEL, "context_length": 128_000, "pricing": fixed},
                        {"id": REPRICED_MODEL, "context_length": 128_000, "pricing": fixed},
                        {"id": UNPRICED_MODEL, "context_length": 128_000, "pricing": variable},
                    ]});
                    ("application/json", list.to_string())
                } else {
                    let reply = json!({
                        "choices": [{"index": 0, "delta": {"content": "hi"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1_000_000, "completion_tokens": 1_000_000}
                    });
                    (
                        "text/event-stream",
                        format!("data: {reply}\n\ndata: [DONE]\n\n"),
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://{address}/api/v1")
}

async fn refresh_models(handle: &shale_app::EngineHandle, rx: &mut Events, card: ProviderId) {
    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(card),
            provider: ProviderKind::OpenRouter,
        })
        .unwrap();
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated {
            provider_id: Some(id),
            ..
        } if id == card => Some(()),
        _ => None,
    })
    .await;
}

/// Starts an engine with an OpenRouter card at `base_url` whose model list is loaded.
async fn start_engine(base_url: &str) -> (shale_app::EngineHandle, Events, Arc<Store>, ProviderId) {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("in-memory store"));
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
    let card = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .iter()
            .find(|p| p.kind == ProviderKind::OpenRouter && p.base_url == base_url)
            .map(|p| p.id),
        _ => None,
    })
    .await;
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(card),
            provider: ProviderKind::OpenRouter,
            account,
            api_key: SecretKey::new("sk-or-test-517"),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated {
            configured_keys, ..
        } if configured_keys.contains(&ProviderKind::OpenRouter) => Some(()),
        _ => None,
    })
    .await;
    refresh_models(&handle, &mut rx, card).await;
    (handle, rx, store, card)
}

#[tokio::test]
async fn chat_replies_keep_the_openrouter_price_of_their_request() {
    let usd_per_million = Arc::new(AtomicU64::new(2));
    let base_url = spawn_openrouter_mock(Arc::clone(&usd_per_million)).await;
    let (handle, mut rx, store, card) = start_engine(&base_url).await;
    // The first reply costs $4 and passes the 50% warning of this budget.
    handle
        .send(AppCommand::UpdateMonthlyBudget {
            monthly_budget_usd: 5.0,
            warning_pct: Some(50.0),
            confirm_over_budget: Some(false),
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| {
        matches!(ev, CoreEvent::PreferencesLoaded { .. }).then_some(())
    })
    .await;

    let mut replies = Vec::new();
    for (model, expected) in [
        (LIVE_ONLY_MODEL, Some(4.0)),
        (REPRICED_MODEL, Some(4.0)),
        (UNPRICED_MODEL, None),
    ] {
        let conv_id = ConversationId::new();
        handle
            .send(AppCommand::SendMessage {
                preset_id: shale_core::ActivePreset::None,
                conversation_id: conv_id,
                parent_id: None,
                content: "price this".into(),
                attachments: Vec::new(),
                provider_id: Some(card),
                provider: ProviderKind::OpenRouter,
                model_id: model.into(),
                params: ModelParams::default(),
                use_knowledge: false,
            })
            .unwrap();
        let message_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                pricing: Some(_),
                status: MessageStatus::Complete,
                ..
            } if conversation_id == conv_id => Some(message_id),
            _ => None,
        })
        .await;
        replies.push((model, message_id, expected));

        if model == LIVE_ONLY_MODEL {
            let spend = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
                CoreEvent::BudgetThresholdCrossed {
                    scope: SpendScope::Monthly,
                    current_spend_usd,
                    ..
                } => Some(current_spend_usd),
                _ => None,
            })
            .await;
            assert!((spend - 4.0).abs() < 1e-9, "budget spend: {spend}");
        }
    }

    // A higher price later must not touch replies that were already made.
    usd_per_million.store(50, Ordering::SeqCst);
    refresh_models(&handle, &mut rx, card).await;
    let summary = store.compute_cost_summary().expect("cost summary");
    for (model, message_id, expected) in replies {
        let cost = store
            .get_message(message_id)
            .expect("stored reply")
            .estimated_cost_usd();
        assert_eq!(cost.is_some(), expected.is_some(), "{model}: {cost:?}");
        let expected_total = expected.unwrap_or(0.0);
        assert!(
            (cost.unwrap_or(0.0) - expected_total).abs() < 1e-9,
            "{model}: {cost:?}"
        );
        let row = summary
            .by_model
            .iter()
            .find(|row| row.model_id == model)
            .unwrap_or_else(|| panic!("no row for {model}"));
        assert_eq!(
            row.unpriced_requests,
            u64::from(expected.is_none()),
            "{model}"
        );
        assert!(
            (row.cost_usd - expected_total).abs() < 1e-9,
            "{model}: {}",
            row.cost_usd
        );
    }
    handle.shutdown();
}

#[tokio::test]
async fn promoted_quick_ask_answer_keeps_its_openrouter_price() {
    let base_url = spawn_openrouter_mock(Arc::new(AtomicU64::new(2))).await;
    let (handle, mut rx, _store, card) = start_engine(&base_url).await;
    let window_id = WindowId::new();
    handle
        .send(AppCommand::RunQuickAsk {
            window_id,
            request_id: 7,
            prompt: "price this".into(),
            provider_id: Some(card),
            provider: ProviderKind::OpenRouter,
            model_id: LIVE_ONLY_MODEL.into(),
            params: ModelParams::default(),
        })
        .unwrap();
    let (usage, latency, pricing) = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::QuickAskCompleted {
            request_id: 7,
            usage,
            latency,
            pricing,
            status: MessageStatus::Complete,
            ..
        } => Some((usage, latency, pricing)),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::PromoteQuickAsk {
            window_id,
            conversation_id: None,
            prompt: "price this".into(),
            response: "hi".into(),
            reasoning: None,
            response_status: Some(MessageStatus::Complete),
            unsent_draft: None,
            provider_id: None,
            provider: ProviderKind::OpenRouter,
            model_id: LIVE_ONLY_MODEL.into(),
            model_chosen: false,
            preset_id: shale_core::ActivePreset::None,
            params: ModelParams::default(),
            usage,
            latency,
            pricing,
        })
        .unwrap();
    let tree = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ConversationLoaded { tree } if tree.len() == 2 => Some(tree),
        _ => None,
    })
    .await;
    assert!((tree.active_path_cost_usd() - 4.0).abs() < 1e-9);
    handle.shutdown();
}
