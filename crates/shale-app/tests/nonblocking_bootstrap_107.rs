//! Regression tests for Issue #107:
//! - Non-blocking engine bootstrap so `run_engine_loop` processes UI commands immediately
//!   while slow keychain probes, MCP startup, initial tree loading, and cost analytics run off-loop.
//! - `CoreEvent::ConversationsLoaded` emitted first during bootstrap.
//! - Quick-ask mode skips initial conversation tree load and persisted MCP server connections.
//! - Early user `SelectConversation` before bootstrap completes is never clobbered by initial tree load.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use shale_app::{EngineConfig, ShaleEngine};
use shale_core::{
    AppCommand, Conversation, CoreEvent, McpServerConfig, McpTransport, Message, SecretKey,
    SecretStore,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::{Notify, mpsc};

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
            query: "searchable_bootstrap_needle_107".to_owned(),
            limit: 10,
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
        })
        .expect("send CreateConversation");

    let created = recv_until(&mut rx, Duration::from_secs(2), |ev| match ev {
        CoreEvent::ProvidersUpdated { .. } => {
            saw_providers_while_blocked = true;
            None
        }
        CoreEvent::ConversationLoaded { tree }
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
