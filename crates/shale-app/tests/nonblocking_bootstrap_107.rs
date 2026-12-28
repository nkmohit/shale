//! Regression tests for Issue #107:
//! - Non-blocking engine bootstrap so `run_engine_loop` processes UI commands immediately
//!   while slow keychain probes, MCP startup, initial tree loading, and cost analytics run off-loop.
//! - `CoreEvent::ConversationsLoaded` emitted first during bootstrap.
//! - Quick-ask mode skips initial conversation tree load and persisted MCP server connections.
//! - Early user `SelectConversation` before bootstrap completes is never clobbered by initial tree load.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use shale_app::engine::{ChatRestoreMark, InitialConversation};
use shale_app::{CoreEventReceiver, EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Conversation, ConversationId, CoreEvent, McpServerConfig, McpTransport, Message,
    MessageStatus, ModelParams, ProviderConfig, ProviderKind, Role, SecretKey, SecretStore,
};
use shale_store::{MemorySecretStore, Store};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Notify;

type ReleaseGate = Arc<(Mutex<bool>, Condvar)>;

/// Custom [`SecretStore`] whose `get()` and `has()` block on a condition variable
/// until released, simulating a locked OS keychain prompt or slow Secret Service
/// probe during engine bootstrap.
struct BootstrapBlockingSecretStore {
    inner: MemorySecretStore,
    probe_entered: Arc<Notify>,
    release: ReleaseGate,
}

impl BootstrapBlockingSecretStore {
    fn new() -> (Arc<Self>, Arc<Notify>, ReleaseGate) {
        let probe_entered = Arc::new(Notify::new());
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let store = Arc::new(Self {
            inner: MemorySecretStore::new(),
            probe_entered: Arc::clone(&probe_entered),
            release: Arc::clone(&release),
        });
        (store, probe_entered, release)
    }

    fn wait_until_released(&self) {
        self.probe_entered.notify_waiters();
        let (lock, cvar) = &*self.release;
        let mut released = lock.lock().expect("lock release gate");
        while !*released {
            released = cvar.wait(released).expect("wait release gate");
        }
    }
}

impl SecretStore for BootstrapBlockingSecretStore {
    fn get(&self, account: &str) -> shale_core::CoreResult<Option<SecretKey>> {
        self.wait_until_released();
        self.inner.get(account)
    }

    fn set(&self, account: &str, secret: &SecretKey) -> shale_core::CoreResult<()> {
        self.inner.set(account, secret)
    }

    fn delete(&self, account: &str) -> shale_core::CoreResult<()> {
        self.inner.delete(account)
    }

    fn has(&self, account: &str) -> shale_core::CoreResult<bool> {
        self.wait_until_released();
        self.inner.has(account)
    }
}

fn release_gate(gate: &ReleaseGate) {
    let (lock, cvar) = &**gate;
    let mut released = lock.lock().expect("lock release gate");
    *released = true;
    cvar.notify_all();
}

fn test_engine_config(quick_ask_mode: bool) -> EngineConfig {
    EngineConfig {
        auto_detect_local: false,
        stream_persist_interval: Duration::from_millis(50),
        max_tool_rounds: 5,
        coalesce_window: Duration::from_millis(8),
        rss_poll_interval: Duration::from_secs(60),
        quick_ask_mode,
        ..EngineConfig::default()
    }
}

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

#[tokio::test]
async fn commands_process_immediately_while_bootstrap_keychain_probe_blocks() {
    let (blocking_secrets, probe_entered, release) = BootstrapBlockingSecretStore::new();
    let secrets: Arc<dyn SecretStore> = blocking_secrets;
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));

    let conv_a = Conversation::new("Alpha Conversation");
    let conv_b = Conversation::new("Beta Conversation");
    let conv_b_id = conv_b.id;
    store.create_conversation(&conv_a).expect("create conv_a");
    store.create_conversation(&conv_b).expect("create conv_b");
    store
        .insert_message(&Message::user(
            conv_a.id,
            None,
            "Alpha initial message".to_owned(),
        ))
        .expect("insert msg_a");
    store
        .insert_message(&Message::user(
            conv_b_id,
            None,
            "searchable_bootstrap_needle_107".to_owned(),
        ))
        .expect("insert msg_b");

    let entered_waiter = probe_entered.notified();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(false),
    );

    // 1. ConversationsLoaded must be the very first bootstrap event and arrive
    //    without waiting on the blocked keychain probe.
    let first_event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for first bootstrap event")
        .expect("event channel closed");
    assert!(
        matches!(first_event, CoreEvent::ConversationsLoaded { .. }),
        "expected ConversationsLoaded first, got {first_event:?}"
    );

    // 2. Confirm bootstrap has entered the blocking keychain probe (`secrets.has()`).
    tokio::time::timeout(Duration::from_secs(2), entered_waiter)
        .await
        .expect("bootstrap should enter keychain probe");

    // 3. While the keychain probe is still blocked, UI commands must be processed immediately.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: conv_b_id,
        })
        .expect("send SelectConversation");

    let mut saw_providers_while_blocked = false;
    let selected = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => {
            saw_providers_while_blocked = true;
            None
        }
        CoreEvent::ConversationLoaded { tree } if tree.conversation().id == conv_b_id => Some(tree),
        _ => None,
    })
    .await;
    assert_eq!(selected.conversation().id, conv_b_id);
    assert!(
        !saw_providers_while_blocked,
        "ProvidersUpdated cannot finish while keychain probe is still blocked"
    );

    handle
        .send(AppCommand::SearchConversations {
            window_id: shale_core::WindowId::new(),
            request_seq: 1,
            query: "searchable_bootstrap_needle_107".to_owned(),
            limit: 10,
            role: None,
            has_code: false,
            sort: shale_core::SearchSort::Relevance,
            group_by_conversation: false,
            offset: 0,
            archived: shale_core::SearchArchivedScope::Exclude,
            tag: None,
            folder_id: None,
        })
        .expect("send SearchConversations");

    let search_hits = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => {
            saw_providers_while_blocked = true;
            None
        }
        CoreEvent::SearchResults { query, hits, .. }
            if query == "searchable_bootstrap_needle_107" =>
        {
            Some(hits)
        }
        _ => None,
    })
    .await;
    assert_eq!(search_hits.len(), 1);
    assert_eq!(search_hits[0].conversation_id, conv_b_id);

    handle
        .send(AppCommand::CreateConversation {
            title: Some("Created While Keychain Blocked".to_owned()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("send CreateConversation");

    let created = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => {
            saw_providers_while_blocked = true;
            None
        }
        CoreEvent::ConversationCreated { tree, .. }
            if tree.conversation().title == "Created While Keychain Blocked" =>
        {
            Some(tree)
        }
        _ => None,
    })
    .await;
    assert_eq!(
        created.conversation().title,
        "Created While Keychain Blocked"
    );
    assert!(
        !saw_providers_while_blocked,
        "keychain probe should still be blocked until explicitly released"
    );

    // 4. Release the keychain gate and confirm ProvidersUpdated completes cleanly.
    release_gate(&release);
    recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => Some(()),
        _ => None,
    })
    .await;

    handle.shutdown();
}

#[tokio::test]
async fn quick_ask_mode_skips_initial_tree_load_and_mcp_startup() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));

    let conv = Conversation::new("Persisted Thread Skipped In Quick Ask");
    store.create_conversation(&conv).expect("create conv");
    store
        .insert_message(&Message::user(conv.id, None, "Hello".to_owned()))
        .expect("insert msg");

    let mcp_cfg = McpServerConfig {
        id: "quick-ask-skipped-mcp".to_owned(),
        name: "Skipped MCP Server".to_owned(),
        transport: McpTransport::Stdio {
            command: "nonexistent-mcp-binary-for-quick-ask-test".to_owned(),
            args: Vec::new(),
            env: Default::default(),
        },
        enabled: true,
        tool_timeout_secs: Some(5),
    };
    store
        .upsert_mcp_server(&mcp_cfg)
        .expect("upsert mcp server");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(true),
    );

    let mut first_event_was_conversations = None;
    let mut got_convs = false;
    let mut got_prefs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut saw_conversation_loaded = false;
    let mut saw_mcp_updated = false;

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_prefs && got_providers && got_cost) {
            let ev = rx.recv().await.expect("event channel closed");
            if first_event_was_conversations.is_none() {
                first_event_was_conversations =
                    Some(matches!(ev, CoreEvent::ConversationsLoaded { .. }));
            }
            match ev {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::PreferencesLoaded { .. } => got_prefs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::ConversationLoaded { .. } => saw_conversation_loaded = true,
                CoreEvent::McpServersUpdated { .. } => saw_mcp_updated = true,
                _ => {}
            }
        }
    })
    .await
    .expect("quick-ask bootstrap did not complete in time");

    // Drain briefly to ensure no delayed initial tree load or MCP snapshot arrives.
    let grace = tokio::time::sleep(Duration::from_millis(150));
    tokio::pin!(grace);
    loop {
        tokio::select! {
            _ = &mut grace => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                match ev {
                    CoreEvent::ConversationLoaded { .. } => saw_conversation_loaded = true,
                    CoreEvent::McpServersUpdated { .. } => saw_mcp_updated = true,
                    _ => {}
                }
            }
        }
    }

    assert_eq!(
        first_event_was_conversations,
        Some(true),
        "ConversationsLoaded must be emitted first"
    );
    assert!(
        !saw_conversation_loaded,
        "quick_ask_mode must skip initial conversation tree loading"
    );
    assert!(
        !saw_mcp_updated,
        "quick_ask_mode must skip persisted MCP server loading and connections"
    );

    handle.shutdown();
}

#[tokio::test]
async fn early_select_conversation_is_not_clobbered_by_bootstrap_first_tree_load() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));

    let conv_first = Conversation::new("First Conversation");
    let conv_second = Conversation::new("Second Conversation");
    let second_id = conv_second.id;
    store
        .create_conversation(&conv_first)
        .expect("create first");
    store
        .create_conversation(&conv_second)
        .expect("create second");

    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(false),
    );

    // Immediately select the second conversation before waiting for any bootstrap event.
    handle
        .send(AppCommand::SelectConversation {
            conversation_id: second_id,
        })
        .expect("send SelectConversation");

    let mut got_convs = false;
    let mut got_providers = false;
    let mut got_cost = false;
    let mut loaded_ids = Vec::new();

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_convs && got_providers && got_cost && loaded_ids.contains(&second_id)) {
            match rx.recv().await.expect("event channel closed") {
                CoreEvent::ConversationsLoaded { .. } => got_convs = true,
                CoreEvent::ProvidersUpdated { .. } => got_providers = true,
                CoreEvent::CostSummaryUpdated { .. } => got_cost = true,
                CoreEvent::ConversationLoaded { tree } => {
                    loaded_ids.push(tree.conversation().id);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("bootstrap + early selection did not complete in time");

    let grace = tokio::time::sleep(Duration::from_millis(120));
    tokio::pin!(grace);
    loop {
        tokio::select! {
            _ = &mut grace => break,
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else { break };
                if let CoreEvent::ConversationLoaded { tree } = ev {
                    loaded_ids.push(tree.conversation().id);
                }
            }
        }
    }

    assert_eq!(
        loaded_ids.last().copied(),
        Some(second_id),
        "bootstrap initial tree load must never clobber an earlier user SelectConversation (loaded={loaded_ids:?})"
    );

    handle.shutdown();
}

#[tokio::test]
async fn early_send_message_does_not_clobber_or_skip_crash_recovery() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));

    // Seed an orphaned streaming message from a prior crash in `conv_orphaned`.
    let conv_orphaned = Conversation::new("Prior Crash Thread");
    let conv_live = Conversation::new("Early Live Turn Thread");
    store
        .create_conversation(&conv_orphaned)
        .expect("create conv_orphaned");
    store
        .create_conversation(&conv_live)
        .expect("create conv_live");

    let orphaned_msg = Message::assistant(
        conv_orphaned.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial output before crash",
        MessageStatus::Streaming,
    );
    store
        .insert_message(&orphaned_msg)
        .expect("insert orphaned_msg");

    // Start a gated local mock OpenAI SSE server so the live stream stays active while
    // bootstrap runs and finishes `recover_interrupted_messages_up_to`.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock openai server");
    let addr = listener.local_addr().expect("local_addr");
    let request_seen = Arc::new(Notify::new());
    let release_stream = Arc::new(Notify::new());
    let req_seen_srv = Arc::clone(&request_seen);
    let release_srv = Arc::clone(&release_stream);
    let server_task = tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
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

        // Write HTTP headers + first chunk, notify test, then wait until released.
        let head = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Cache-Control: no-cache\r\n",
            "Connection: close\r\n\r\n",
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello \"},\"finish_reason\":null}]}\n\n"
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.flush().await;
        req_seen_srv.notify_waiters();

        release_srv.notified().await;
        let tail = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let _ = socket.write_all(tail.as_bytes()).await;
        let _ = socket.flush().await;
    });

    let mut provider_cfg = ProviderConfig::for_kind(ProviderKind::OpenAi);
    provider_cfg.display_name = "Mock OpenAI".to_owned();
    provider_cfg.base_url = format!("http://{addr}/v1");
    provider_cfg.enabled = true;
    store
        .upsert_provider_config(&provider_cfg)
        .expect("upsert provider");
    secrets
        .set(
            &provider_cfg.keychain_account,
            &SecretKey::new("sk-test-bootstrap"),
        )
        .expect("set api key");

    let req_waiter = request_seen.notified();
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(&store),
        secrets,
        test_engine_config(false),
    );

    // Send a live message immediately on startup before waiting for any bootstrap event.
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conv_live.id,
            parent_id: None,
            content: "Early prompt".to_owned(),
            attachments: Vec::new(),
            provider_id: Some(provider_cfg.id),
            provider: ProviderKind::OpenAi,
            model_id: "gpt-4.1".to_owned(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .expect("send early SendMessage");

    // Wait for both bootstrap ConversationsLoaded (which runs after crash recovery)
    // and the mock server receiving the live stream request.
    let mut saw_convs_loaded = false;
    let mut live_assistant_id = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        req_waiter.await;
        while !(saw_convs_loaded && live_assistant_id.is_some()) {
            match rx.recv().await.expect("event channel closed") {
                CoreEvent::ConversationsLoaded { .. } => saw_convs_loaded = true,
                CoreEvent::StreamDelta {
                    conversation_id,
                    message_id,
                    ..
                } if conversation_id == conv_live.id => {
                    live_assistant_id = Some(message_id);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for bootstrap recovery and active early stream");

    let live_assistant_id = live_assistant_id.expect("live assistant message id");

    // 1. Pre-startup orphaned row MUST be recovered to Cancelled (never skipped).
    assert_eq!(
        store
            .get_message(orphaned_msg.id)
            .expect("get orphaned")
            .status,
        MessageStatus::Cancelled,
        "pre-startup orphaned streaming row must still be recovered even when an early SendMessage runs"
    );

    // 2. Post-startup live turn MUST still be Streaming in SQLite (never clobbered).
    assert_eq!(
        store
            .get_message(live_assistant_id)
            .expect("get live assistant")
            .status,
        MessageStatus::Streaming,
        "bootstrap crash recovery must never clobber an active post-startup live stream"
    );

    // Release the mock stream and verify the live assistant turn completes cleanly.
    release_stream.notify_waiters();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::StreamFinished {
            conversation_id,
            message_id,
            ..
        } if conversation_id == conv_live.id && message_id == live_assistant_id => Some(()),
        _ => None,
    })
    .await;

    let completed = store
        .get_message(live_assistant_id)
        .expect("get completed assistant");
    assert_eq!(completed.role, Role::Assistant);
    assert_eq!(completed.status, MessageStatus::Complete);
    assert_eq!(completed.content, "hello world");

    handle.shutdown();
    let _ = server_task.await;
}

#[tokio::test]
async fn auto_detect_local_emits_after_conversations_loaded_and_initial_models() {
    // Run several iterations to catch any scheduling race when localhost :11434/:1234
    // immediately return ECONNREFUSED faster than Task 1's SQLite round-trips.
    for iter in 0..5 {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open_in_memory(Arc::clone(&secrets)).expect("open store"));
        let conv = Conversation::new(format!("Auto Detect Ordering {iter}"));
        store.create_conversation(&conv).expect("create conv");

        let mut cfg = test_engine_config(false);
        cfg.auto_detect_local = true;

        let (handle, mut rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            Arc::clone(&store),
            secrets,
            cfg,
        );

        let first_event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for first event")
            .expect("event channel closed");
        assert!(
            matches!(first_event, CoreEvent::ConversationsLoaded { .. }),
            "iteration {iter}: expected ConversationsLoaded first even with auto_detect_local=true, got {first_event:?}"
        );

        // Confirm LocalRuntimesDiscovered arrives strictly after initial built-in ModelsUpdated.
        let mut saw_initial_models = false;
        let mut saw_local_runtimes = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !saw_local_runtimes {
                match rx.recv().await.expect("event channel closed") {
                    CoreEvent::ModelsUpdated { .. } => saw_initial_models = true,
                    CoreEvent::LocalRuntimesDiscovered { .. } => {
                        assert!(
                            saw_initial_models,
                            "iteration {iter}: LocalRuntimesDiscovered arrived before built-in ModelsUpdated"
                        );
                        saw_local_runtimes = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for LocalRuntimesDiscovered");

        handle.shutdown();
    }
}

/// Starts the engine with `initial` and returns the ids of the chats it loads, plus
/// the titles of any notifications, until it has been quiet for a while.
async fn startup_chats(
    store: &Arc<Store>,
    initial: InitialConversation,
    early_command: Option<AppCommand>,
) -> (Vec<ConversationId>, Vec<String>) {
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        Arc::clone(store),
        Arc::new(MemorySecretStore::new()),
        EngineConfig {
            initial_conversation: initial,
            chat_restore_mark: Some(ChatRestoreMark::new(store)),
            ..test_engine_config(false)
        },
    );
    if let Some(command) = early_command {
        handle.send(command).expect("send early command");
    }
    let mut loaded = Vec::new();
    let mut notifications = Vec::new();
    let mut listed = false;
    loop {
        // The list always comes first; the chat, if any, follows right after it.
        let limit = Duration::from_millis(if listed { 300 } else { 5_000 });
        match tokio::time::timeout(limit, rx.recv()).await {
            Ok(Some(CoreEvent::ConversationsLoaded { .. })) => listed = true,
            Ok(Some(CoreEvent::ConversationLoaded { tree })) => {
                loaded.push(tree.conversation().id);
            }
            Ok(Some(CoreEvent::Notification { title, .. })) => notifications.push(title),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert!(listed, "bootstrap must list the conversations");
    handle.shutdown();
    (loaded, notifications)
}

#[tokio::test]
async fn startup_loads_the_saved_chat_and_tolerates_a_deleted_one() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets).expect("open store"));
    let conversations: Vec<Conversation> = ["One", "Two", "Three"]
        .into_iter()
        .map(Conversation::new)
        .collect();
    for conversation in &conversations {
        store.create_conversation(conversation).expect("create");
    }

    // At most one of these is first in the sidebar, so this cannot pass by accident.
    for conversation in &conversations {
        let (loaded, _) =
            startup_chats(&store, InitialConversation::Saved(conversation.id), None).await;
        assert_eq!(loaded, vec![conversation.id]);
        let next_launch = ChatRestoreMark::new(&store);
        assert!(next_launch.left_by_last_launch(), "nothing drew the chat");
        next_launch.clear();
    }

    let deleted = InitialConversation::Saved(ConversationId::new());
    let (loaded, notifications) = startup_chats(&store, deleted, None).await;
    assert_eq!(loaded, Vec::new(), "a deleted chat must leave a new chat");
    assert_eq!(notifications, Vec::<String>::new());

    let (loaded, _) = startup_chats(&store, InitialConversation::NewChat, None).await;
    assert_eq!(loaded, Vec::new());
    assert!(
        !ChatRestoreMark::new(&store).left_by_last_launch(),
        "no chat was opened, so none is marked"
    );

    // A chat asked for at the start wins over the saved one.
    let requested = conversations[2].id;
    let (loaded, _) = startup_chats(
        &store,
        InitialConversation::Saved(conversations[0].id),
        Some(AppCommand::SelectConversation {
            conversation_id: requested,
        }),
    )
    .await;
    assert_eq!(loaded.last(), Some(&requested));
}
