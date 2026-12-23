//! Regression tests for issue #436: one running instance per database, launch
//! handoff to it, and crash recovery that never touches a live instance's rows.

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use shale_app::{
    EngineConfig, EngineHandle, InstanceLock, LaunchClaim, LaunchRequest, ShaleEngine,
    claim_or_forward, serve_launch_requests,
};
use shale_core::{
    AppCommand, Conversation, CoreEvent, McpServerConfig, McpTransport, Message, MessageStatus,
    ProviderKind, SecretStore,
};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(10);
/// Database path handed to the re-executed test binary in the crash test.
const CRASH_DB_ENV: &str = "SHALE_TEST_CRASH_OWNER_DB";

fn open_store(db: &Path) -> Arc<Store> {
    Arc::new(Store::open(db, Arc::new(MemorySecretStore::new())).expect("open store"))
}

fn acquire(db: &Path) -> Option<InstanceLock> {
    InstanceLock::try_acquire(db).expect("try_acquire")
}

fn claim_primary(db: &Path) -> Arc<InstanceLock> {
    match claim_or_forward(db, LaunchRequest::OpenWindow, TIMEOUT).expect("claim") {
        LaunchClaim::Primary(Some(lock)) => lock,
        other => panic!("expected to own the database, got {other:?}"),
    }
}

fn spawn_engine(
    store: &Arc<Store>,
    quick_ask_mode: bool,
) -> (EngineHandle, mpsc::UnboundedReceiver<CoreEvent>) {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let config = EngineConfig {
        auto_detect_local: false,
        rss_poll_interval: Duration::from_secs(60),
        quick_ask_mode,
        ..EngineConfig::default()
    };
    let runtime = tokio::runtime::Handle::current();
    ShaleEngine::spawn_on(&runtime, Arc::clone(store), secrets, config)
}

async fn wait_for(
    rx: &mut mpsc::UnboundedReceiver<CoreEvent>,
    matches: impl Fn(&CoreEvent) -> bool,
) {
    tokio::time::timeout(TIMEOUT, async {
        while !matches(&rx.recv().await.expect("event channel closed")) {}
    })
    .await
    .expect("timed out waiting for a CoreEvent");
}

/// `ConversationsLoaded` is emitted right after the crash recovery step.
fn recovery_is_over(event: &CoreEvent) -> bool {
    matches!(event, CoreEvent::ConversationsLoaded { .. })
}

/// Launch listener running on its own runtime, as in the application.
struct Owner {
    stop: CancellationToken,
    runtime: tokio::runtime::Runtime,
    requests: mpsc::UnboundedReceiver<LaunchRequest>,
}

impl Owner {
    fn listen(lock: Arc<InstanceLock>) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let stop = CancellationToken::new();
        let (tx, requests) = mpsc::unbounded_channel();
        runtime.spawn(serve_launch_requests(lock, tx, stop.clone()));
        Self {
            stop,
            runtime,
            requests,
        }
    }

    fn expect_forwarded(&mut self, db: &Path, request: LaunchRequest) {
        let claim = claim_or_forward(db, request, TIMEOUT).expect("claim");
        assert!(matches!(claim, LaunchClaim::Forwarded), "got {claim:?}");
        assert_eq!(self.requests.try_recv(), Ok(request));
    }

    fn quit(self) {
        self.stop.cancel();
        self.runtime.shutdown_timeout(TIMEOUT);
    }
}

#[tokio::test]
async fn second_engine_leaves_in_flight_rows_of_the_first_alone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let first_store = open_store(&db);
    let (first, mut first_rx) = spawn_engine(&first_store, false);
    wait_for(&mut first_rx, recovery_is_over).await;

    let conversation = Conversation::new("Live reply");
    first_store.create_conversation(&conversation).unwrap();
    let reply = Message::assistant(
        conversation.id,
        None,
        ProviderKind::OpenAi,
        "gpt-4.1",
        "partial",
        MessageStatus::Streaming,
    );
    first_store.insert_message(&reply).unwrap();
    let status = |store: &Store| {
        let tree = store.load_tree(conversation.id).unwrap();
        tree.get(reply.id).expect("reply").status.clone()
    };

    for quick_ask_mode in [true, false] {
        let second_store = open_store(&db);
        let (second, mut second_rx) = spawn_engine(&second_store, quick_ask_mode);
        wait_for(&mut second_rx, recovery_is_over).await;
        assert_eq!(status(&second_store), MessageStatus::Streaming);
        second.shutdown_and_wait().await;
    }

    // With the owner gone the row really is orphaned, so the next owner repairs it.
    first.shutdown_and_wait().await;
    let deadline = Instant::now() + TIMEOUT;
    while acquire(&db).is_none() {
        assert!(Instant::now() < deadline, "engine kept the instance lock");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (next, mut next_rx) = spawn_engine(&first_store, false);
    wait_for(&mut next_rx, recovery_is_over).await;
    assert_eq!(status(&first_store), MessageStatus::Cancelled);
    next.shutdown_and_wait().await;
}

#[tokio::test]
async fn workspace_window_starts_mcp_servers_skipped_by_a_quick_ask_engine() {
    let store = Arc::new(Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap());
    store
        .upsert_mcp_server(&McpServerConfig {
            id: "late-mcp".to_owned(),
            name: "Late MCP".to_owned(),
            transport: McpTransport::Stdio {
                command: "nonexistent-mcp-binary-for-issue-436".to_owned(),
                args: Vec::new(),
                env: Default::default(),
            },
            enabled: true,
            tool_timeout_secs: Some(5),
        })
        .unwrap();
    let (handle, mut rx) = spawn_engine(&store, true);
    wait_for(&mut rx, recovery_is_over).await;

    handle.send(AppCommand::SyncWindowState).unwrap();
    wait_for(&mut rx, |event| {
        matches!(event, CoreEvent::McpServersUpdated { servers, .. }
            if servers.iter().any(|(config, _)| config.id == "late-mcp"))
    })
    .await;
    handle.shutdown_and_wait().await;
}

#[test]
fn second_launch_hands_its_request_to_the_owner() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("first-launch").join("shale.db");
    let mut owner = Owner::listen(claim_primary(&db));
    owner.expect_forwarded(&db, LaunchRequest::QuickAsk);
    owner.expect_forwarded(&db, LaunchRequest::OpenWindow);

    // Another database is independent.
    let other = claim_primary(&dir.path().join("other.db"));
    drop(other);

    // After a clean exit the next launch becomes the owner.
    owner.quit();
    let mut next = Owner::listen(claim_primary(&db));
    next.expect_forwarded(&db, LaunchRequest::QuickAsk);
    next.quit();
}

#[test]
fn launch_waits_for_an_owner_that_is_shutting_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let lock = acquire(&db).expect("lock");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(lock);
    });
    drop(claim_primary(&db));
    release.join().unwrap();
}

#[test]
fn live_owner_that_does_not_answer_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let _lock = acquire(&db).expect("lock");
    let err = claim_or_forward(&db, LaunchRequest::QuickAsk, Duration::from_millis(100))
        .expect_err("the owner has no endpoint");
    assert!(err.to_string().contains("already running"), "{err}");
}

#[test]
fn database_without_a_usable_lock_still_starts() {
    let memory = claim_or_forward(Path::new(":memory:"), LaunchRequest::OpenWindow, TIMEOUT);
    assert!(matches!(memory, Ok(LaunchClaim::Primary(None))));

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("shale.db.lock")).unwrap();
    let db = dir.path().join("shale.db");
    let unlockable = claim_or_forward(&db, LaunchRequest::OpenWindow, TIMEOUT);
    assert!(matches!(unlockable, Ok(LaunchClaim::Primary(None))));
}

/// Not a test of its own: the crash test runs this binary again with
/// [`CRASH_DB_ENV`] set to get an owner process it can kill.
#[test]
fn crash_owner_process() {
    let Some(db) = std::env::var_os(CRASH_DB_ENV) else {
        return;
    };
    let db = Path::new(&db);
    let mut owner = Owner::listen(claim_primary(db));
    owner.expect_forwarded(db, LaunchRequest::OpenWindow);
    println!("\nowner-ready");
    // Lives until it is killed, or until the parent goes away and closes stdin.
    let _ = std::io::stdin().read(&mut [0u8; 1]);
}

#[test]
fn lock_and_socket_left_by_a_crash_do_not_block_startup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_owner_process", "--nocapture"])
        .env(CRASH_DB_ENV, &db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn owner process");
    let ready = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|line| line == "owner-ready");
    assert!(ready, "owner process did not start");
    assert!(acquire(&db).is_none(), "the live process owns the database");

    child.kill().expect("kill owner");
    child.wait().expect("reap owner");
    assert!(dir.path().join("shale.db.lock").exists());
    #[cfg(unix)]
    assert!(dir.path().join("shale.db.sock").exists());

    let started = Instant::now();
    let mut owner = Owner::listen(claim_primary(&db));
    assert!(started.elapsed() < Duration::from_secs(3));
    owner.expect_forwarded(&db, LaunchRequest::QuickAsk);
    owner.quit();
}

/// Runs the real binary, which must exit before it opens SQLite or a window.
#[test]
fn quick_ask_binary_forwards_and_exits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let mut owner = Owner::listen(claim_primary(&db));

    let mut child = Command::new(env!("CARGO_BIN_EXE_shale"))
        .arg("--db")
        .arg(&db)
        .arg("--quick-ask")
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn shale");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the second instance kept running");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
    assert_eq!(owner.requests.try_recv(), Ok(LaunchRequest::QuickAsk));
    assert!(
        !db.exists(),
        "the second instance must not open the database"
    );
    owner.quit();
}

#[cfg(unix)]
#[test]
fn socket_falls_back_when_the_database_path_cannot_hold_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Longer than any `sockaddr_un` path.
    let long = dir.path().join("d".repeat(150)).join("shale.db");
    // A user file that happens to have the socket's name is not ours to delete.
    let taken = dir.path().join("shale.db");
    std::fs::write(dir.path().join("shale.db.sock"), "keep me").unwrap();

    for db in [&long, &taken] {
        let mut owner = Owner::listen(claim_primary(db));
        owner.expect_forwarded(db, LaunchRequest::QuickAsk);
        owner.quit();
    }
    let kept = std::fs::read_to_string(dir.path().join("shale.db.sock")).unwrap();
    assert_eq!(kept, "keep me");
}
