//! End-to-end engine tests for issue #108:
//! - Reusing cached `Arc<dyn LlmProvider>` and HTTP keep-alive connections across
//!   consecutive turns, Arena columns, and `RefreshModels`.
//! - Avoiding redundant keychain reads (`SecretStore::get`) on every turn/column.
//! - Invalidating the cached provider config and client immediately on
//!   `SaveApiKey`, `DeleteApiKey`, and `SaveProviderConfig`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, ArenaTarget, CoreError, CoreEvent, CoreResult, MessageStatus, ModelParams,
    ProviderConfig, ProviderKind, SecretKey, SecretStore,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// SecretStore wrapper that counts `get()` calls separately from `has()` checks.
struct CountingSecretStore {
    inner: MemorySecretStore,
    get_calls: AtomicUsize,
}

impl CountingSecretStore {
    fn new() -> Self {
        Self {
            inner: MemorySecretStore::new(),
            get_calls: AtomicUsize::new(0),
        }
    }

    fn get_calls(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    fn reset_get_calls(&self) {
        self.get_calls.store(0, Ordering::SeqCst);
    }
}

impl SecretStore for CountingSecretStore {
    fn get(&self, account: &str) -> CoreResult<Option<SecretKey>> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> CoreResult<()> {
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> CoreResult<()> {
        self.inner.delete(account)
    }

    fn has(&self, account: &str) -> CoreResult<bool> {
        self.inner.has(account)
    }
}

/// Minimal HTTP/1.1 keep-alive OpenAI-compatible mock server that tracks
/// accepted TCP connections, handled HTTP requests, and `Authorization` headers.
struct KeepAliveMockServer {
    base_url: String,
    accepts: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    auth_headers: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for KeepAliveMockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl KeepAliveMockServer {
    async fn start(reply_text: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let accepts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let auth_headers = Arc::new(Mutex::new(Vec::new()));

        let accepts_srv = Arc::clone(&accepts);
        let requests_srv = Arc::clone(&requests);
        let auth_srv = Arc::clone(&auth_headers);

        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::SeqCst);
                let requests_conn = Arc::clone(&requests_srv);
                let auth_conn = Arc::clone(&auth_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 4096];
                    loop {
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                            let Ok(n) = stream.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        };

                        let headers_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let mut content_length = 0usize;
                        for line in headers_str.lines() {
                            if let Some(val) = line
                                .strip_prefix("content-length:")
                                .or_else(|| line.strip_prefix("Content-Length:"))
                            {
                                content_length = val.trim().parse::<usize>().unwrap_or(0);
                            }
                            if let Some(val) = line
                                .strip_prefix("authorization:")
                                .or_else(|| line.strip_prefix("Authorization:"))
                            {
                                auth_conn
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .push(val.trim().to_owned());
                            }
                        }

                        while buf.len() < header_end + content_length {
                            let Ok(n) = stream.read(&mut tmp).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        buf.drain(..header_end + content_length);
                        requests_conn.fetch_add(1, Ordering::SeqCst);

                        let is_models = headers_str.starts_with("GET /v1/models");
                        let resp = if is_models {
                            let body = r#"{"data":[{"id":"gpt-4o"},{"id":"gpt-4o-mini"}]}"#;
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            let sse = format!(
                                "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{reply_text}\"}},\"finish_reason\":null}}]}}\n\n\
                                 data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6}}}}\n\n\
                                 data: [DONE]\n\n"
                            );
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{}",
                                sse.len(),
                                sse
                            )
                        };
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            accepts,
            requests,
            auth_headers,
            task,
        }
    }

    fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn auth_headers(&self) -> Vec<String> {
        self.auth_headers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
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
    .expect("bootstrap timed out");
}

async fn setup_provider(
    handle: &shale_app::EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    base_url: String,
    api_key: &str,
) -> ProviderConfig {
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    cfg.base_url = base_url;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("send SaveProviderConfig");
    let saved_cfg = recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. } => providers
            .into_iter()
            .find(|p| p.kind == ProviderKind::OpenAi),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(saved_cfg.id),
            provider: ProviderKind::OpenAi,
            account: saved_cfg.keychain_account.clone(),
            api_key: SecretKey::new(api_key),
        })
        .expect("send SaveApiKey");
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    saved_cfg
}

async fn send_turn_and_wait_status(
    handle: &shale_app::EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    conversation_id: shale_core::ConversationId,
    provider_id: Option<shale_core::ProviderId>,
    text: &str,
) -> MessageStatus {
    handle
        .send(AppCommand::SendMessage {
            conversation_id,
            parent_id: None,
            content: text.to_owned(),
            attachments: Vec::new(),
            provider_id,
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: None,
        })
        .expect("send SendMessage");
    recv_until(rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id: cid,
            status,
            ..
        } if cid == conversation_id => Some(status),
        CoreEvent::StreamError {
            conversation_id: cid,
            error,
            ..
        } if cid == conversation_id => Some(MessageStatus::Error(error)),
        _ => None,
    })
    .await
}

#[tokio::test]
async fn reuses_cached_provider_and_keepalive_connection_across_turns() -> Result<(), CoreError> {
    let mock = KeepAliveMockServer::start("pong").await;
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let cfg = setup_provider(&handle, &mut rx, mock.base_url.clone(), "sk-turn-test").await;
    let conv_id = shale_core::ConversationId::new();
    secrets.reset_get_calls();

    for i in 1..=3 {
        let status = send_turn_and_wait_status(
            &handle,
            &mut rx,
            conv_id,
            Some(cfg.id),
            &format!("ping {i}"),
        )
        .await;
        assert_eq!(status, MessageStatus::Complete, "turn {i} must complete");
    }

    assert_eq!(
        secrets.get_calls(),
        1,
        "keychain secrets.get() must be called only once across 3 turns"
    );
    assert_eq!(mock.requests(), 3);
    assert_eq!(
        mock.accepts(),
        1,
        "3 consecutive turns must reuse a single HTTP keep-alive TCP connection"
    );

    handle.shutdown();
    Ok(())
}

#[tokio::test]
async fn reuses_cached_provider_across_concurrent_arena_columns() -> Result<(), CoreError> {
    let mock = KeepAliveMockServer::start("arena-ok").await;
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let cfg = setup_provider(&handle, &mut rx, mock.base_url.clone(), "sk-arena-test").await;
    secrets.reset_get_calls();

    let targets = vec![
        ArenaTarget {
            provider_id: Some(cfg.id),
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: Some(cfg.id),
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o-mini".to_owned(),
            params: ModelParams::default(),
        },
        ArenaTarget {
            provider_id: None,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4o".to_owned(),
            params: ModelParams::default(),
        },
    ];

    handle
        .send(AppCommand::RunArena {
            window_id: shale_core::WindowId::new(),
            prompt: "Compare models".to_owned(),
            targets,
        })
        .expect("send RunArena");

    let session_id = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ArenaStarted { session, .. } => Some(session.id),
        _ => None,
    })
    .await;

    let mut completed = 0usize;
    tokio::time::timeout(Duration::from_secs(10), async {
        while completed < 3 {
            if let CoreEvent::ArenaColumnFinished {
                session_id: sid,
                status,
                ..
            } = rx.recv().await.expect("channel closed")
                && sid == session_id
            {
                assert_eq!(status, MessageStatus::Complete);
                completed += 1;
            }
        }
    })
    .await
    .expect("arena columns timed out");

    assert_eq!(
        secrets.get_calls(),
        1,
        "single-flight provider cache must read keychain only once across 3 concurrent Arena columns"
    );
    assert_eq!(mock.requests(), 3);

    handle.shutdown();
    Ok(())
}

#[tokio::test]
async fn invalidates_cache_on_save_and_delete_api_key() -> Result<(), CoreError> {
    let mock = KeepAliveMockServer::start("auth-ok").await;
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let cfg = setup_provider(&handle, &mut rx, mock.base_url.clone(), "sk-key-v1").await;
    let conv_id = shale_core::ConversationId::new();
    secrets.reset_get_calls();

    // Turn 1 uses sk-key-v1.
    let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "turn 1").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(secrets.get_calls(), 1);
    assert_eq!(mock.auth_headers(), vec!["Bearer sk-key-v1"]);

    // Rotate API key -> must invalidate cache.
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAi,
            account: cfg.keychain_account.clone(),
            api_key: SecretKey::new("sk-key-v2"),
        })
        .expect("send SaveApiKey v2");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    // Turn 2 must pick up sk-key-v2 (1 new keychain read), and Turn 3 must reuse it (0 extra reads).
    let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "turn 2").await;
    assert_eq!(status, MessageStatus::Complete);
    let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "turn 3").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(secrets.get_calls(), 2);
    assert_eq!(
        mock.auth_headers(),
        vec!["Bearer sk-key-v1", "Bearer sk-key-v2", "Bearer sk-key-v2"]
    );
    // Even across key rotation, HttpClientPool reuses the keep-alive TCP connection.
    assert_eq!(mock.accepts(), 1);

    // Delete API key -> must invalidate cache so next turn fails with missing key instead of using stale key.
    handle
        .send(AppCommand::DeleteApiKey {
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAi,
            account: cfg.keychain_account.clone(),
        })
        .expect("send DeleteApiKey");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "turn 4").await;
    assert!(
        matches!(status, MessageStatus::Error(_)),
        "expected auth error after DeleteApiKey, got {status:?}"
    );
    assert_eq!(
        mock.requests(),
        3,
        "deleted API key must not send stale Bearer token to upstream server"
    );

    handle.shutdown();
    Ok(())
}

#[tokio::test]
async fn invalidates_cache_on_save_provider_config() -> Result<(), CoreError> {
    let mock_a = KeepAliveMockServer::start("from-a").await;
    let mock_b = KeepAliveMockServer::start("from-b").await;
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let mut cfg = setup_provider(&handle, &mut rx, mock_a.base_url.clone(), "sk-cfg-test").await;
    let conv_id = shale_core::ConversationId::new();

    // Turn 1 hits mock A.
    let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "hit a").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(mock_a.requests(), 1);
    assert_eq!(mock_b.requests(), 0);

    // Update base_url to mock B via SaveProviderConfig -> must invalidate cache.
    let provider_id = cfg.id;
    cfg.base_url = mock_b.base_url.clone();
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("send updated SaveProviderConfig");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    // Turn 2 must hit mock B, not cached mock A.
    let status =
        send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(provider_id), "hit b").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(mock_a.requests(), 1);
    assert_eq!(mock_b.requests(), 1);

    handle.shutdown();
    Ok(())
}

#[tokio::test]
async fn reuses_cached_provider_across_refresh_models_and_chat_turn() -> Result<(), CoreError> {
    let mock = KeepAliveMockServer::start("hello").await;
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    let cfg = setup_provider(&handle, &mut rx, mock.base_url.clone(), "sk-refresh-test").await;
    let conv_id = shale_core::ConversationId::new();
    secrets.reset_get_calls();

    handle
        .send(AppCommand::RefreshModels {
            provider_id: Some(cfg.id),
            provider: ProviderKind::OpenAi,
        })
        .expect("send RefreshModels");
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ModelsUpdated { provider_id, .. } if provider_id == Some(cfg.id) => Some(()),
        _ => None,
    })
    .await;

    let status =
        send_turn_and_wait_status(&handle, &mut rx, conv_id, Some(cfg.id), "after refresh").await;
    assert_eq!(status, MessageStatus::Complete);

    assert_eq!(
        secrets.get_calls(),
        1,
        "RefreshModels and subsequent SendMessage must share the cached provider without re-reading keychain"
    );
    assert_eq!(mock.requests(), 2);

    handle.shutdown();
    Ok(())
}

#[tokio::test]
async fn reuses_cached_default_kind_provider_after_deleting_persisted_configs()
-> Result<(), CoreError> {
    let secrets = Arc::new(CountingSecretStore::new());
    let store = Arc::new(
        Store::open_in_memory(Arc::clone(&secrets) as Arc<dyn SecretStore>).expect("open store"),
    );

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        Arc::clone(&secrets) as Arc<dyn SecretStore>,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;

    // Delete every persisted OpenAI provider config so subsequent lookups with
    // `provider_id: None` fall back to `ProviderCacheKey::DefaultKind(ProviderKind::OpenAi)`.
    let openai_ids: Vec<_> = store
        .list_provider_configs()
        .expect("list_provider_configs")
        .into_iter()
        .filter(|c| c.kind == ProviderKind::OpenAi)
        .map(|c| c.id)
        .collect();
    assert!(
        !openai_ids.is_empty(),
        "expected seeded OpenAI provider config before deletion"
    );
    for provider_id in openai_ids {
        handle
            .send(AppCommand::DeleteProviderConfig { provider_id })
            .expect("send DeleteProviderConfig");
        recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
            CoreEvent::ProvidersUpdated { .. } => Some(()),
            _ => None,
        })
        .await;
    }
    assert!(
        store
            .list_provider_configs()
            .expect("list_provider_configs")
            .iter()
            .all(|c| c.kind != ProviderKind::OpenAi),
        "all persisted OpenAI configs should be deleted"
    );

    secrets.reset_get_calls();
    let conv_id = shale_core::ConversationId::new();

    // Send 3 consecutive turns with `provider_id: None` so each resolves via
    // `ProviderCacheKey::DefaultKind(ProviderKind::OpenAi)`. Without a key
    // configured, chat fails locally with an auth error, after resolving and
    // caching the fallback provider client on the first turn.
    for prompt in ["default turn 1", "default turn 2", "default turn 3"] {
        let status = send_turn_and_wait_status(&handle, &mut rx, conv_id, None, prompt).await;
        assert!(
            matches!(status, MessageStatus::Error(_)),
            "expected auth error for keyless DefaultKind turn, got {status:?}"
        );
    }

    assert_eq!(
        secrets.get_calls(),
        1,
        "DefaultKind fallback provider must hit the cache and read keychain only once across 3 turns"
    );

    handle.shutdown();
    Ok(())
}
