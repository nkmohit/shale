//! Async concurrency, state-machine, and error-handling regression tests for
//! [`ShaleEngine`] covering mid-stream conversation switching, active-stream
//! races during send/edit/regenerate/switch/delete, single-flight latest-wins
//! search ordering, non-blocking command dispatch, and SQLite write error
//! surfacing.

use std::sync::{Arc, Condvar, Mutex};

use std::time::{Duration, Instant};

use shale_app::{EngineConfig, EngineHandle, ShaleEngine};

use shale_bench::{
    DEFAULT_SEED, MOCK_ARENA_MODELS, MockServerConfig, expected_response_tokens, spawn_mock_server,
};

use shale_core::{
    AppCommand, Conversation, ConversationId, CoreEvent, Message, MessageId, MessageStatus,
    ModelParams, NotificationLevel, ProviderConfig, ProviderKind, SecretKey, SecretStore, WindowId,
};

use shale_store::{MemorySecretStore, Store};

use shale_ui::ShaleUiState;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use tokio::net::TcpListener;

use tokio::sync::{Notify, mpsc};

mod compaction_lane;
mod compaction_races;
mod conversation_switching;
mod search_keychain_and_persistence;
mod stream_supersede_and_delete;

fn test_engine_config(stream_persist_interval: Duration) -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval,
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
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

async fn configure_openai_compat_provider(
    handle: &EngineHandle,
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    base_url: String,
) {
    let mut cfg = ProviderConfig::for_kind(ProviderKind::OpenAiCompatible);
    cfg.base_url = base_url;
    cfg.enabled = true;
    handle
        .send(AppCommand::SaveProviderConfig { config: cfg })
        .expect("send SaveProviderConfig");
    recv_until(rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ProvidersUpdated { providers, .. }
            if providers
                .iter()
                .any(|p| p.kind == ProviderKind::OpenAiCompatible) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;
}

/// Scripted step for [`spawn_gated_sse_server`].
enum SseStep {
    Delta {
        text: &'static str,
        reasoning: Option<&'static str>,
    },
    WaitGate(Arc<Notify>),
    Signal(Arc<Notify>),
}

struct ScriptedResponse {
    steps: Vec<SseStep>,
}

/// Spawns a deterministic local OpenAI-compatible SSE server whose responses are
/// driven by scripted steps and [`Notify`] gates, recording every incoming JSON
/// request body in arrival order.
async fn spawn_gated_sse_server(
    scripts: Vec<ScriptedResponse>,
) -> (
    String,
    Arc<Mutex<Vec<serde_json::Value>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gated SSE server");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://{addr}/v1");

    let recorded_requests: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let scripts_queue = Arc::new(Mutex::new(std::collections::VecDeque::from(scripts)));
    let reqs_clone = Arc::clone(&recorded_requests);

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let scripts_q = Arc::clone(&scripts_queue);
            let reqs = Arc::clone(&reqs_clone);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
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

                let body_bytes = header_end.map_or(&[][..], |end| &buf[end..]);
                let req_json: serde_json::Value =
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null);
                if let Ok(mut guard) = reqs.lock() {
                    guard.push(req_json);
                }

                let script = scripts_q.lock().ok().and_then(|mut q| q.pop_front());
                let response_head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                if socket.write_all(response_head.as_bytes()).await.is_err() {
                    return;
                }

                if let Some(script) = script {
                    for step in script.steps {
                        match step {
                            SseStep::Delta { text, reasoning } => {
                                let mut delta_obj = serde_json::Map::new();
                                if !text.is_empty() {
                                    delta_obj.insert("content".into(), serde_json::json!(text));
                                }
                                if let Some(r) = reasoning {
                                    delta_obj
                                        .insert("reasoning_content".into(), serde_json::json!(r));
                                }
                                let chunk = serde_json::json!({
                                    "id": "chatcmpl-gated",
                                    "object": "chat.completion.chunk",
                                    "choices": [{
                                        "index": 0,
                                        "delta": delta_obj,
                                        "finish_reason": serde_json::Value::Null
                                    }]
                                });
                                let frame = format!("data: {chunk}\n\n");
                                if socket.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                                let _ = socket.flush().await;
                            }
                            SseStep::WaitGate(gate) => {
                                gate.notified().await;
                            }
                            SseStep::Signal(sig) => {
                                sig.notify_waiters();
                            }
                        }
                    }
                }

                let finish = serde_json::json!({
                    "id": "chatcmpl-gated",
                    "object": "chat.completion.chunk",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 10, "completion_tokens": 12 }
                });
                let tail = format!("data: {finish}\n\ndata: [DONE]\n\n");
                let _ = socket.write_all(tail.as_bytes()).await;
                let _ = socket.flush().await;
                let _ = socket.shutdown().await;
            });
        }
    });

    (base_url, recorded_requests, task)
}

type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

/// Custom [`SecretStore`] whose `set()` blocks on a condition variable until
/// released, simulating an OS keychain unlock prompt or slow IPC.
struct BlockingSecretStore {
    inner: MemorySecretStore,
    set_entered: Arc<Notify>,
    release: ReleaseGate,
}

impl BlockingSecretStore {
    fn new() -> (Arc<Self>, Arc<Notify>, ReleaseGate) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let store = Arc::new(Self {
            inner: MemorySecretStore::new(),
            set_entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (store, entered, release)
    }
}

impl SecretStore for BlockingSecretStore {
    fn get(&self, account: &str) -> shale_core::CoreResult<Option<SecretKey>> {
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> shale_core::CoreResult<()> {
        self.set_entered.notify_waiters();
        let (lock, cvar) = &*self.release;
        let mut released = lock.lock().expect("lock");
        while !*released {
            released = cvar.wait(released).expect("wait");
        }
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> shale_core::CoreResult<()> {
        self.inner.delete(account)
    }
}
