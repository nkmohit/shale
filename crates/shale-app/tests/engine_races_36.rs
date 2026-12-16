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
    AppCommand, Conversation, ConversationId, CoreEvent, Message, MessageStatus, ModelParams,
    NotificationLevel, ProviderConfig, ProviderKind, SecretKey, SecretStore,
};
use shale_store::{MemorySecretStore, Store};
use shale_ui::ShaleUiState;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};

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

#[tokio::test]
async fn mid_stream_conversation_switch_away_and_back_drops_zero_tokens() {
    let gate_after_first = Arc::new(Notify::new());
    let gate_after_middle = Arc::new(Notify::new());
    let middle_sent = Arc::new(Notify::new());

    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Alpha ",
                reasoning: Some("Think-1 "),
            },
            SseStep::Delta {
                text: "Beta ",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate_after_first)),
            SseStep::Delta {
                text: "Gamma ",
                reasoning: Some("Think-2 "),
            },
            SseStep::Delta {
                text: "Delta ",
                reasoning: None,
            },
            SseStep::Signal(Arc::clone(&middle_sent)),
            SseStep::WaitGate(Arc::clone(&gate_after_middle)),
            SseStep::Delta {
                text: "Epsilon",
                reasoning: Some("Think-3"),
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    // Huge 60s persist interval proves we never rely on the 500ms timer.
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let mut ui = ShaleUiState::default();

    // Create Conversation A and Conversation B.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Conv A".into()),
            folder_id: None,
            preset_id: None,
        })
        .expect("create A");
    let conv_a = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let found = match &ev {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().title == "Conv A" => {
                Some(tree.conversation().id)
            }
            _ => None,
        };
        ui.apply_core_event(ev);
        found
    })
    .await;

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Conv B".into()),
            folder_id: None,
            preset_id: None,
        })
        .expect("create B");
    let conv_b = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let found = match &ev {
            CoreEvent::ConversationLoaded { tree } if tree.conversation().title == "Conv B" => {
                Some(tree.conversation().id)
            }
            _ => None,
        };
        ui.apply_core_event(ev);
        found
    })
    .await;

    // Select Conversation A and start streaming.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a,
        })
        .expect("select A");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a,
            parent_id: None,
            content: "Stream across switches".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send message");

    // Wait until UI sees "Alpha Beta " on A.
    let msg_a_id = recv_until(&mut rx, Duration::from_secs(3), |ev| {
        ui.apply_core_event(ev);
        let tree = ui.active_tree.as_ref()?;
        if tree.conversation().id != conv_a {
            return None;
        }
        let assistant = tree
            .current_active_path()
            .into_iter()
            .find(|m| m.role == shale_core::Role::Assistant)?;
        (assistant.content == "Alpha Beta ").then_some(assistant.id)
    })
    .await;

    // Switch away to Conversation B before the 60s checkpoint ever fires.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_b,
        })
        .expect("select B");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_b
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // Switching away must have flushed buffered tokens to SQLite already!
    let flushed_in_db = store.get_message(msg_a_id).expect("get msg A");
    assert_eq!(
        flushed_in_db.content, "Alpha Beta ",
        "switching away mid-stream must flush buffered tokens without waiting for 500ms interval"
    );

    // Release middle tokens ("Gamma Delta ") while UI is still viewing Conversation B.
    let middle_waiter = middle_sent.notified();
    gate_after_first.notify_one();
    tokio::time::timeout(Duration::from_secs(3), middle_waiter)
        .await
        .expect("middle chunks sent");

    // Wait until engine emits the Delta containing "Delta " (which UI ignores while on B).
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let saw_delta = matches!(
            &ev,
            CoreEvent::StreamDelta {
                conversation_id,
                text_delta,
                ..
            } if *conversation_id == conv_a && text_delta.contains("Delta")
        );
        ui.apply_core_event(ev);
        saw_delta.then_some(())
    })
    .await;

    // Switch back to Conversation A mid-stream!
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a,
        })
        .expect("select A back");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // UI must already have every single token emitted while away!
    let mid_content = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_a_id))
        .map(|m| (m.content.clone(), m.reasoning.clone()))
        .expect("msg A in UI");
    assert_eq!(
        mid_content.0, "Alpha Beta Gamma Delta ",
        "switching back mid-stream must overlay live buffer with zero dropped or duplicated tokens"
    );
    assert_eq!(
        mid_content.1.as_deref(),
        Some("Think-1 Think-2 "),
        "switching back mid-stream must also overlay live reasoning buffer"
    );

    // Release final chunk and complete stream.
    gate_after_middle.notify_one();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let done = matches!(
            &ev,
            CoreEvent::StreamFinished {
                conversation_id,
                message_id,
                status: MessageStatus::Complete,
                ..
            } if *conversation_id == conv_a && *message_id == msg_a_id
        );
        ui.apply_core_event(ev);
        done.then_some(())
    })
    .await;

    let final_ui_msg = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_a_id))
        .expect("final msg A in UI");
    assert_eq!(final_ui_msg.content, "Alpha Beta Gamma Delta Epsilon");
    assert_eq!(
        final_ui_msg.reasoning.as_deref(),
        Some("Think-1 Think-2 Think-3")
    );
    assert_eq!(final_ui_msg.status, MessageStatus::Complete);

    let final_db_msg = store.get_message(msg_a_id).expect("final msg A in SQLite");
    assert_eq!(final_db_msg.content, "Alpha Beta Gamma Delta Epsilon");
    assert_eq!(
        final_db_msg.reasoning.as_deref(),
        Some("Think-1 Think-2 Think-3")
    );
    assert_eq!(final_db_msg.status, MessageStatus::Complete);

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn rapid_repeated_conversation_switching_under_continuous_stream_has_zero_drops_or_dupes() {
    let mock = spawn_mock_server(MockServerConfig::ephemeral(120.0, 2, 48))
        .await
        .expect("spawn mock server");

    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock.base_url_v1()).await;

    let mut ui = ShaleUiState::default();

    let conv_a = Conversation::new("Rapid A");
    let conv_a_id = conv_a.id;
    store.create_conversation(&conv_a).expect("create A");
    let conv_b = Conversation::new("Rapid B");
    let conv_b_id = conv_b.id;
    store.create_conversation(&conv_b).expect("create B");

    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a_id,
        })
        .expect("select A");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a_id
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    let model = MOCK_ARENA_MODELS[0].0.to_owned();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_a_id,
            parent_id: None,
            content: "Stream while switching rapidly".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: model.clone(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");

    // Fire 8 rapid B -> A switch pairs while tokens continuously stream!
    let mut switches_done = 0usize;
    let mut next_switch = tokio::time::interval(Duration::from_millis(25));
    let mut assistant_id = None;
    let mut finished = false;

    tokio::time::timeout(Duration::from_secs(8), async {
        while !finished {
            tokio::select! {
                _ = next_switch.tick(), if switches_done < 8 => {
                    let target = if switches_done.is_multiple_of(2) { conv_b_id } else { conv_a_id };
                    handle
                        .send(AppCommand::SelectConversation { conversation_id: target })
                        .expect("rapid switch");
                    switches_done += 1;
                }
                maybe_ev = rx.recv() => {
                    let ev = maybe_ev.expect("channel closed");
                    if let CoreEvent::StreamFinished {
                        conversation_id,
                        message_id,
                        status,
                        ..
                    } = &ev && *conversation_id == conv_a_id {
                        assert_eq!(*status, MessageStatus::Complete);
                        assistant_id = Some(*message_id);
                        finished = true;
                    }
                    ui.apply_core_event(ev);
                }
            }
        }
    })
    .await
    .expect("stream did not finish in time");

    // Ensure final active conversation is A.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_a_id,
        })
        .expect("select A final");
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_a_id
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    let expected: String = expected_response_tokens(&model, 48, DEFAULT_SEED).concat();
    let msg_id = assistant_id.expect("assistant id");
    let rendered = ui
        .active_tree
        .as_ref()
        .and_then(|t| t.get(msg_id))
        .expect("rendered message");
    assert_eq!(
        rendered.content, expected,
        "rapid mid-stream switching must drop 0 tokens and duplicate 0 tokens"
    );
    assert_eq!(rendered.status, MessageStatus::Complete);

    handle.shutdown();
    mock.shutdown().await;
}

#[tokio::test]
async fn concurrent_send_edit_regenerate_and_switch_branch_drain_superseded_stream_first() {
    let gate_1 = Arc::new(Notify::new());
    let gate_2 = Arc::new(Notify::new());
    let gate_3 = Arc::new(Notify::new());
    let gate_4 = Arc::new(Notify::new());

    let scripts = vec![
        // Stream 1: will be superseded by SendMessage
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream1-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_1)),
                SseStep::Delta {
                    text: "ShouldNotArrive1",
                    reasoning: None,
                },
            ],
        },
        // Stream 2 (from second SendMessage): will be superseded by EditAndBranch
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream2-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_2)),
                SseStep::Delta {
                    text: "ShouldNotArrive2",
                    reasoning: None,
                },
            ],
        },
        // Stream 3 (from EditAndBranch): will be superseded by Regenerate
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream3-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_3)),
                SseStep::Delta {
                    text: "ShouldNotArrive3",
                    reasoning: None,
                },
            ],
        },
        // Stream 4 (from Regenerate): will be superseded by SwitchBranch
        ScriptedResponse {
            steps: vec![
                SseStep::Delta {
                    text: "Stream4-Partial",
                    reasoning: None,
                },
                SseStep::WaitGate(Arc::clone(&gate_4)),
                SseStep::Delta {
                    text: "ShouldNotArrive4",
                    reasoning: None,
                },
            ],
        },
    ];

    let (base_url, recorded_reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let conv = Conversation::new("Race Guard Conv");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    // 1. Start Stream 1
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "First prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send 1");

    let mut u1_id = None;
    let m1_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id && message.role == shale_core::Role::User => {
            u1_id = Some(message.id);
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Stream1-Partial") => {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    let u1_id = u1_id.expect("u1_id");

    // 2. While Stream 1 is active, send a second SendMessage!
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Second prompt while first is streaming".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send 2");

    let mut saw_m1_cancelled = false;
    let m2_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m1_id => {
            saw_m1_cancelled = true;
            None
        }
        CoreEvent::MessageAdded {
            conversation_id,
            message,
        } if conversation_id == conv_id && message.role == shale_core::Role::User => {
            assert!(
                saw_m1_cancelled,
                "Stream 1 must finish cancelling BEFORE SendMessage inserts the new user message"
            );
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m1_id
            && text_delta.contains("Stream2-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;

    let m1_db = store.get_message(m1_id).expect("m1 in SQLite");
    assert_eq!(m1_db.status, MessageStatus::Cancelled);
    assert_eq!(m1_db.content, "Stream1-Partial");
    // Verify second request saw Stream1-Partial in history cleanly.
    {
        let reqs = recorded_reqs.lock().expect("reqs");
        assert!(reqs.len() >= 2, "expected at least 2 requests");
        let second_msgs = reqs[1]["messages"].as_array().expect("messages array");
        assert!(
            second_msgs.iter().any(|m| {
                m["role"] == "assistant"
                    && m["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("Stream1-Partial"))
            }),
            "prompt history should include flushed cancelled assistant turn"
        );
    }

    // 3. While Stream 2 is active, send EditAndBranch on u1_id!
    handle
        .send(AppCommand::EditAndBranch {
            conversation_id: conv_id,
            target_message_id: u1_id,
            new_content: "Edited Branch B prompt".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("edit and branch");

    let mut saw_m2_cancelled = false;
    let mut saw_branch_b_loaded = false;
    let m3_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m2_id => {
            assert!(
                !saw_branch_b_loaded,
                "stale StreamFinished for m2 must NEVER arrive after new branch ConversationLoaded"
            );
            saw_m2_cancelled = true;
            None
        }
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
            assert!(
                saw_m2_cancelled,
                "m2 must finish cancelling BEFORE EditAndBranch loads the new branch"
            );
            saw_branch_b_loaded = true;
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m2_id
            && text_delta.contains("Stream3-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_message(m2_id).expect("m2 in DB").status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(m2_id).expect("m2 in DB").content,
        "Stream2-Partial"
    );

    // 4. While Stream 3 is active, send Regenerate on m3_id!
    handle
        .send(AppCommand::Regenerate {
            conversation_id: conv_id,
            assistant_message_id: m3_id,
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("regenerate");

    let mut saw_m3_cancelled = false;
    let mut saw_regen_loaded = false;
    let m4_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m3_id => {
            assert!(
                !saw_regen_loaded,
                "stale StreamFinished for m3 must NEVER arrive after Regenerate ConversationLoaded"
            );
            saw_m3_cancelled = true;
            None
        }
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_id => {
            assert!(
                saw_m3_cancelled,
                "m3 must finish cancelling BEFORE Regenerate loads the sibling branch"
            );
            saw_regen_loaded = true;
            None
        }
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id
            && message_id != m3_id
            && text_delta.contains("Stream4-Partial") =>
        {
            Some(message_id)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        store.get_message(m3_id).expect("m3 in DB").status,
        MessageStatus::Cancelled
    );
    assert_eq!(
        store.get_message(m3_id).expect("m3 in DB").content,
        "Stream3-Partial"
    );

    // 5. While Stream 4 is active, SwitchBranch back to m3_id's sibling!
    handle
        .send(AppCommand::SwitchBranch {
            conversation_id: conv_id,
            message_id: m4_id,
            delta: -1,
        })
        .expect("switch branch");

    let mut saw_m4_cancelled = false;
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == m4_id => {
            saw_m4_cancelled = true;
            None
        }
        CoreEvent::ConversationLoaded { tree }
            if tree.conversation().id == conv_id
                && tree.conversation().active_leaf == Some(m3_id) =>
        {
            assert!(
                saw_m4_cancelled,
                "m4 must finish cancelling BEFORE SwitchBranch reloads the conversation"
            );
            Some(())
        }
        _ => None,
    })
    .await;

    let m4_db = store.get_message(m4_id).expect("m4 in DB");
    assert_eq!(m4_db.status, MessageStatus::Cancelled);
    assert_eq!(m4_db.content, "Stream4-Partial");

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn delete_conversation_mid_stream_drains_and_suppresses_post_delete_events() {
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Streaming before delete...",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: "Must never appear",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let conv = Conversation::new("Delete Mid-Stream");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Start streaming then delete me".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");

    // Wait until first delta arrives so stream is actively running.
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Streaming before delete") => {
            Some(())
        }
        _ => None,
    })
    .await;

    // Delete conversation mid-stream!
    handle
        .send(AppCommand::DeleteConversation {
            conversation_id: conv_id,
        })
        .expect("delete");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ConversationDeleted { conversation_id } if conversation_id == conv_id => {
            Some(())
        }
        CoreEvent::StreamFinished {
            conversation_id, ..
        } if conversation_id == conv_id => {
            panic!("DeleteConversation must suppress StreamFinished for the deleted conversation");
        }
        _ => None,
    })
    .await;

    // Release server gate and observe events for 200 ms: ZERO post-delete events for conv_id.
    gate.notify_waiters();
    let mut cost_events_after_delete = 0usize;
    let deadline = tokio::time::sleep(Duration::from_millis(200));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                match ev {
                    CoreEvent::StreamDelta { conversation_id, .. }
                    | CoreEvent::StreamFinished { conversation_id, .. }
                    | CoreEvent::StreamError { conversation_id, .. }
                    | CoreEvent::ToolCallUpdated { conversation_id, .. }
                    | CoreEvent::ToolApprovalRequested { conversation_id, .. }
                        if conversation_id == conv_id =>
                    {
                        panic!("unexpected post-deletion stream event for deleted conversation: {ev:?}");
                    }
                    CoreEvent::Notification { level: NotificationLevel::Error, title, message } => {
                        panic!("unexpected error notification after DeleteConversation ({title}): {message}");
                    }
                    CoreEvent::CostSummaryUpdated { .. } => {
                        cost_events_after_delete += 1;
                    }
                    _ => {}
                }
            }
        }
    }

    // At most 1 CostSummaryUpdated from DeleteConversation itself (never a second from dying stream).
    assert!(
        cost_events_after_delete <= 1,
        "expected at most 1 CostSummaryUpdated from delete, got {cost_events_after_delete}"
    );
    assert!(
        !store.conversation_exists(conv_id).expect("exists check"),
        "deleted conversation must be removed from SQLite"
    );

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn rapid_search_conversations_never_emits_stale_out_of_order_results() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    // Seed 150 conversations with broad term "rust" so prefix search does real FTS5 work,
    // plus one unique needle conversation.
    for i in 0..150 {
        let conv = Conversation::new(format!("Rust Thread #{i}"));
        let cid = conv.id;
        store.create_conversation(&conv).expect("create conv");
        let msg = Message::user(
            cid,
            None,
            format!(
                "rust runtime async scheduler performance benchmark iteration {i} with tokio channels"
            ),
        );
        store.insert_message(&msg).expect("insert msg");
    }
    let needle_conv = Conversation::new("Needle Thread");
    let needle_cid = needle_conv.id;
    store
        .create_conversation(&needle_conv)
        .expect("create needle conv");
    store
        .insert_message(&Message::user(
            needle_cid,
            None,
            "zxq_unique_needle_36 exact search target".to_owned(),
        ))
        .expect("insert needle msg");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;

    let mut ui = ShaleUiState::default();

    // Fire 10 bursts of rapid keystroke queries ending in the unique needle.
    let burst = [
        "r",
        "ru",
        "rus",
        "rust",
        "rust ",
        "rust a",
        "rust as",
        "rust async",
        "runtime",
        "benchmark",
        "tokio",
        "zxq_unique_needle_36",
    ];
    for round in 0..5 {
        for q in &burst {
            handle
                .send(AppCommand::SearchConversations {
                    query: (*q).to_owned(),
                    limit: 50,
                })
                .expect("send search");
        }

        let mut received_queries = Vec::new();
        recv_until(&mut rx, Duration::from_secs(5), |ev| {
            if let CoreEvent::SearchResults {
                ref query,
                ref hits,
                ..
            } = ev
            {
                received_queries.push(query.clone());
                let is_final = query == "zxq_unique_needle_36";
                let hit_count = hits.len();
                ui.apply_core_event(ev);
                if is_final {
                    assert_eq!(hit_count, 1, "unique needle must match exactly 1 hit");
                    return Some(());
                }
            } else {
                ui.apply_core_event(ev);
            }
            None
        })
        .await;

        // Wait briefly to confirm NO stale prefix query arrives AFTER the final query.
        let grace = tokio::time::sleep(Duration::from_millis(80));
        tokio::pin!(grace);
        loop {
            tokio::select! {
                _ = &mut grace => break,
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else { break };
                    if let CoreEvent::SearchResults { ref query, .. } = ev {
                        panic!(
                            "round {round}: stale SearchResults({query:?}) arrived AFTER latest query (received so far: {received_queries:?})"
                        );
                    }
                    ui.apply_core_event(ev);
                }
            }
        }

        assert_eq!(ui.search_query, "zxq_unique_needle_36");
        assert_eq!(ui.search_hits.len(), 1);
        assert_eq!(ui.search_hits[0].conversation_id, needle_cid);
    }

    handle.shutdown();
}

#[tokio::test]
async fn blocking_keychain_io_never_stalls_stop_generation_or_search() {
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Slow stream running...",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: "Should be cancelled",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let (blocking_secrets, set_entered, release_keychain) = BlockingSecretStore::new();
    let secrets: Arc<dyn SecretStore> = blocking_secrets;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    let conv = Conversation::new("Unblocked Stop Test");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");
    store
        .insert_message(&Message::user(
            conv_id,
            None,
            "searchable_while_keychain_blocked".to_owned(),
        ))
        .expect("insert searchable msg");

    // Start slow streaming turn.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Start slow stream".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");

    let msg_id = recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Slow stream") => Some(message_id),
        _ => None,
    })
    .await;

    // Trigger a SaveApiKey that blocks indefinitely inside OS keychain `set()`.
    let entered_waiter = set_entered.notified();
    handle
        .send(AppCommand::SaveApiKey {
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            account: ProviderKind::OpenAiCompatible
                .default_keychain_account()
                .to_owned(),
            api_key: SecretKey::new("sk-test-blocking-keychain-36"),
        })
        .expect("send SaveApiKey");
    tokio::time::timeout(Duration::from_secs(3), entered_waiter)
        .await
        .expect("SaveApiKey should enter blocking secret store");

    // While SaveApiKey is COMPLETELY BLOCKED, StopGeneration must still cancel promptly!
    let stop_started = Instant::now();
    handle
        .send(AppCommand::StopGeneration {
            conversation_id: conv_id,
            message_id: Some(msg_id),
        })
        .expect("send StopGeneration");

    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            status: MessageStatus::Cancelled,
            ..
        } if conversation_id == conv_id && message_id == msg_id => Some(()),
        _ => None,
    })
    .await;
    assert!(
        stop_started.elapsed() < Duration::from_secs(1),
        "StopGeneration must not be stalled by blocked SaveApiKey (took {:?})",
        stop_started.elapsed()
    );

    // SearchConversations must ALSO remain completely responsive while SaveApiKey is blocked!
    handle
        .send(AppCommand::SearchConversations {
            query: "searchable_while_keychain_blocked".into(),
            limit: 10,
        })
        .expect("send search");
    let hits = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::SearchResults { query, hits, .. }
            if query == "searchable_while_keychain_blocked" =>
        {
            Some(hits)
        }
        _ => None,
    })
    .await;
    assert_eq!(hits.len(), 1);

    // Release the blocked keychain and confirm SaveApiKey completes cleanly.
    {
        let (lock, cvar) = &*release_keychain;
        let mut released = lock.lock().expect("lock");
        *released = true;
        cvar.notify_all();
    }
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "API Key Saved" => Some(()),
        _ => None,
    })
    .await;

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn sqlite_persistence_errors_are_surfaced_instead_of_silently_swallowed() {
    // 1. Corrupt persisted theme settings JSON so handle_import_zed_theme fails on SQLite read/write.
    let gate = Arc::new(Notify::new());
    let scripts = vec![ScriptedResponse {
        steps: vec![
            SseStep::Delta {
                text: "Hello before DB fault",
                reasoning: None,
            },
            SseStep::WaitGate(Arc::clone(&gate)),
            SseStep::Delta {
                text: " final",
                reasoning: None,
            },
        ],
    }];

    let (base_url, _reqs, server_task) = spawn_gated_sse_server(scripts).await;
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store.clone(),
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, base_url).await;

    store
        .set_setting("ui.imported_themes_json", "{corrupt-json-not-an-array")
        .expect("inject corrupt setting");

    let valid_zed_theme = r##"{
        "name": "Fault Test",
        "themes": [{
            "name": "Fault Dark",
            "appearance": "dark",
            "style": {
                "background": "#111111",
                "surface.background": "#222222",
                "text": "#eeeeee",
                "text.accent": "#00aaff"
            }
        }]
    }"##;

    handle
        .send(AppCommand::ImportZedTheme {
            json: valid_zed_theme.into(),
        })
        .expect("send ImportZedTheme");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::ThemesImported { .. } => {
            panic!("ThemesImported must NOT be emitted when SQLite theme persistence fails");
        }
        CoreEvent::Notification {
            level: NotificationLevel::Success,
            title,
            ..
        } if title == "Theme Imported" => {
            panic!("green Theme Imported success toast must NOT be emitted when persistence fails");
        }
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Theme Import Failed" => Some(()),
        _ => None,
    })
    .await;

    // 2. Simulate unexpected SQLite persistence failure during stream completion
    //    (remove row directly from SQLite bypassing AppCommand::DeleteConversation).
    let conv = Conversation::new("DB Fault Stream");
    let conv_id = conv.id;
    store.create_conversation(&conv).expect("create conv");

    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_id,
            parent_id: None,
            content: "Trigger stream persistence error".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
        })
        .expect("send");

    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::StreamDelta {
            conversation_id,
            text_delta,
            ..
        } if conversation_id == conv_id && text_delta.contains("Hello before DB fault") => Some(()),
        _ => None,
    })
    .await;

    // Delete underlying DB row directly (not via engine DeleteConversation) so final
    // `store.update_message` fails with StoreError::NotFound on a non-deleted conversation.
    store
        .delete_conversation(conv_id)
        .expect("remove row directly");
    gate.notify_one();

    let mut saw_storage_error = false;
    recv_until(&mut rx, Duration::from_secs(3), |ev| match ev {
        CoreEvent::Notification {
            level: NotificationLevel::Error,
            title,
            ..
        } if title == "Storage Error" => {
            saw_storage_error = true;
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
        saw_storage_error,
        "stream completion SQLite persistence failure must surface NotificationLevel::Error"
    );

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn rapid_select_conversation_enforces_latest_selection_wins() {
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).expect("open store"));

    let mut ids: Vec<ConversationId> = Vec::new();
    for i in 0..8 {
        let conv = Conversation::new(format!("Select Target {i}"));
        let cid = conv.id;
        store.create_conversation(&conv).expect("create conv");
        store
            .insert_message(&Message::user(cid, None, format!("Message in {i}")))
            .expect("insert msg");
        ids.push(cid);
    }

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(Duration::from_secs(60)),
    );
    // Wait for full bootstrap including its initial auto-selected ConversationLoaded
    // (for the most recently updated conversation) so that bootstrap's load cannot
    // race with or be misread as the final rapid SelectConversation below.
    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut initial_loaded: Option<ConversationId> = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && initial_loaded.is_some()) {
            match rx.recv().await.expect("channel closed during bootstrap") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::ConversationLoaded { tree } => {
                    initial_loaded = Some(tree.conversation().id);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap did not emit initial ConversationLoaded in time");

    // Ensure the final target differs from bootstrap's initially loaded conversation.
    if ids.last().copied() == initial_loaded {
        ids.reverse();
    }

    // Fire all 8 selections back-to-back without awaiting.
    for &cid in &ids {
        handle
            .send(AppCommand::SelectConversation {
                conversation_id: cid,
            })
            .expect("select");
    }

    let expected_last = *ids.last().expect("last id");
    assert_ne!(
        Some(expected_last),
        initial_loaded,
        "final selection target should differ from bootstrap auto-selection"
    );
    let mut ui = ShaleUiState::default();
    recv_until(&mut rx, Duration::from_secs(3), |ev| {
        let matched = matches!(
            &ev,
            CoreEvent::ConversationLoaded { tree } if tree.conversation().id == expected_last
        );
        ui.apply_core_event(ev);
        matched.then_some(())
    })
    .await;

    // Drain briefly to verify NO older selection arrives AFTER the latest selection!
    let grace = tokio::time::sleep(Duration::from_millis(100));
    tokio::pin!(grace);
    loop {
        tokio::select! {
            _ = &mut grace => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                if let CoreEvent::ConversationLoaded { ref tree } = ev {
                    panic!(
                        "stale ConversationLoaded({}) arrived AFTER latest selection ({expected_last})",
                        tree.conversation().id
                    );
                }
                ui.apply_core_event(ev);
            }
        }
    }

    assert_eq!(
        ui.active_tree.as_ref().map(|t| t.conversation().id),
        Some(expected_last)
    );

    handle.shutdown();
}
