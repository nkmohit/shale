//! Regression tests for issue #436: one running instance per database, launch
//! handoff to it, and crash recovery that never touches a live instance's rows.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use shale_app::diagnostics::Diagnostics;
use shale_app::startup::{
    StartupErrorPresenter, StartupErrorReport, StartupFailed, claim_startup_database,
    prepare_startup,
};
use shale_app::{
    ActivationToken, CliConfig, CoreEventReceiver, EngineConfig, EngineHandle, ForwardedLaunch,
    InstanceLock, LaunchClaim, LaunchKind, LaunchRequest, RunningInstance, ShaleEngine,
    claim_or_forward, forward_to_running,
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

const OPEN_WINDOW: LaunchRequest = LaunchRequest::new(LaunchKind::OpenWindow);
const QUICK_ASK: LaunchRequest = LaunchRequest::new(LaunchKind::QuickAsk);

fn claim_primary(db: &Path) -> RunningInstance {
    match claim_or_forward(db, &OPEN_WINDOW, TIMEOUT).expect("claim") {
        LaunchClaim::Primary(instance) if instance.lock().is_some() => instance,
        other => panic!("expected to own the database, got {other:?}"),
    }
}

/// The message for the user after a launch that got no window within `timeout`.
fn refused_launch(db: &Path, timeout: Duration) -> String {
    claim_or_forward(db, &QUICK_ASK, timeout)
        .expect_err("the launch must be refused")
        .to_string()
}

fn spawn_engine(store: &Arc<Store>, quick_ask_mode: bool) -> (EngineHandle, CoreEventReceiver) {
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

async fn wait_for(rx: &mut CoreEventReceiver, matches: impl Fn(&CoreEvent) -> bool) {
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

/// An owner whose UI shows a window for every launch.
struct Owner {
    instance: RunningInstance,
    ui_stop: CancellationToken,
    shown: std::sync::mpsc::Receiver<LaunchRequest>,
}

impl Owner {
    fn listen(instance: RunningInstance) -> Self {
        let ui_stop = CancellationToken::new();
        let (tx, mut launches) = mpsc::channel::<ForwardedLaunch>(8);
        let (shown_tx, shown) = std::sync::mpsc::channel();
        // Ends when `instance` drops its sender.
        std::thread::spawn(move || {
            while let Some(launch) = launches.blocking_recv() {
                let _ = shown_tx.send(launch.request().clone());
                launch.confirm_shown();
            }
        });
        instance.serve(tx, ui_stop.clone());
        Self {
            instance,
            ui_stop,
            shown,
        }
    }

    fn expect_forwarded(&self, db: &Path, request: &LaunchRequest) {
        let claim = claim_or_forward(db, request, TIMEOUT).expect("claim");
        assert!(matches!(claim, LaunchClaim::Forwarded), "got {claim:?}");
        assert_eq!(self.shown.try_recv().as_ref(), Ok(request));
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
    let owner = Owner::listen(claim_primary(&db));
    owner.expect_forwarded(&db, &QUICK_ASK);
    owner.expect_forwarded(&db, &OPEN_WINDOW);
    let with_token = LaunchRequest {
        kind: LaunchKind::QuickAsk,
        activation_token: ActivationToken::new("compositor-token_TIME42"),
        target: None,
    };
    owner.expect_forwarded(&db, &with_token);
    assert!(forward_to_running(&db, &QUICK_ASK, TIMEOUT).expect("forward"));
    assert_eq!(owner.shown.try_recv(), Ok(QUICK_ASK));

    // Another database is independent.
    drop(claim_primary(&dir.path().join("other.db")));

    // After a clean exit the next launch becomes the owner.
    drop(owner);
    let next = Owner::listen(claim_primary(&db));
    next.expect_forwarded(&db, &QUICK_ASK);
}

#[test]
fn quick_check_for_an_owner_leaves_no_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("missing").join("shale.db");
    assert!(!forward_to_running(&db, &QUICK_ASK, TIMEOUT).expect("no owner"));
    assert!(!dir.path().join("missing").exists());
}

#[test]
fn launch_during_startup_waits_until_a_window_can_be_shown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let instance = claim_primary(&db);

    let message = refused_launch(&db, Duration::from_secs(1));
    assert!(message.contains("still opening or recovering"), "{message}");

    let second = std::thread::spawn(move || forward_to_running(&db, &QUICK_ASK, TIMEOUT));
    std::thread::sleep(Duration::from_millis(200));
    assert!(!second.is_finished(), "nothing has been shown yet");
    let owner = Owner::listen(instance);
    assert!(second.join().unwrap().expect("forward"));
    assert_eq!(owner.shown.try_recv(), Ok(QUICK_ASK));
}

#[test]
fn launch_is_sent_to_the_open_question_about_a_damaged_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let instance = claim_primary(&db);
    instance.set_asking_user();

    let started = Instant::now();
    // The listener may still be starting, which takes one more attempt.
    let message = refused_launch(&db, TIMEOUT);
    assert!(message.contains("waiting for your answer"), "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "no need to wait"
    );
}

#[test]
fn hanging_owner_is_reported_and_does_not_open_a_late_window() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let instance = claim_primary(&db);
    let (tx, mut launches) = mpsc::channel(8);
    // Nobody reads `launches`, like a UI thread that hangs.
    instance.serve(tx, CancellationToken::new());

    let started = Instant::now();
    let message = refused_launch(&db, Duration::from_secs(1));
    assert!(message.contains("no answer in time"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(4));

    let launch = launches.try_recv().expect("the request arrived");
    let deadline = Instant::now() + TIMEOUT;
    while !launch.is_abandoned() {
        assert!(Instant::now() < deadline, "the hang-up went unnoticed");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn launch_while_the_owner_quits_takes_over() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let owner = Owner::listen(claim_primary(&db));
    owner.expect_forwarded(&db, &QUICK_ASK);
    owner.ui_stop.cancel();

    let quitting = std::thread::spawn(move || {
        // The engine drains and the WAL is checkpointed while the lock is held.
        std::thread::sleep(Duration::from_millis(300));
        let Owner {
            instance, shown, ..
        } = owner;
        drop(instance);
        shown.try_recv()
    });
    let next = claim_primary(&db);
    assert!(
        quitting.join().unwrap().is_err(),
        "a closing instance must not accept launches"
    );
    drop(next);
}

#[cfg(unix)]
#[test]
fn unknown_or_long_messages_never_reach_the_ui() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let owner = Owner::listen(claim_primary(&db));
    owner.expect_forwarded(&db, &QUICK_ASK);

    let long = format!("quick-ask {}\n", "x".repeat(100_000));
    for message in ["quit\n", "quick-ask\nquick-ask\u{7}\n\u{0}", &long] {
        let mut client =
            std::os::unix::net::UnixStream::connect(dir.path().join("shale.db.sock")).unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        // The owner may hang up before all of it is written.
        let _ = client.write_all(message.as_bytes());
        if message.starts_with("quick-ask\n") {
            // Only the first line of a connection counts.
            let mut reply = [0u8; 6];
            client.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"shown\n");
            assert_eq!(owner.shown.try_recv(), Ok(QUICK_ASK));
        } else {
            let mut reply = Vec::new();
            let _ = client.read_to_end(&mut reply);
            assert!(reply.is_empty(), "{reply:?}");
        }
    }
    assert!(owner.shown.try_recv().is_err());
    owner.expect_forwarded(&db, &OPEN_WINDOW);
}

#[derive(Default)]
struct RecordingPresenter(Mutex<Vec<StartupErrorReport>>);

impl StartupErrorPresenter for RecordingPresenter {
    fn present(&self, report: &StartupErrorReport) {
        self.0.lock().unwrap().push(report.clone());
    }
}

/// Rescue, backup and migration all happen in `prepare_startup`, which needs the claim.
#[test]
fn damaged_database_is_left_alone_while_another_instance_owns_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    std::fs::write(&db, b"this is not a database at all").unwrap();
    let config = CliConfig {
        db_path: Some(db.clone()),
        ..CliConfig::default()
    };
    let presenter = RecordingPresenter::default();
    let diagnostics = Diagnostics::default();
    let claim =
        |timeout| claim_startup_database(&config, &OPEN_WINDOW, timeout, &diagnostics, &presenter);

    let owner = claim_primary(&db);
    let refused = claim(Duration::from_secs(1));
    assert!(matches!(refused, Err(StartupFailed::Presented)));
    let report = presenter.0.lock().unwrap().pop().expect("one report");
    assert!(
        report.message.contains("still opening"),
        "{}",
        report.message
    );
    let untouched = || {
        std::fs::read(&db).unwrap() == b"this is not a database at all"
            && std::fs::read_dir(dir.path()).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("corrupt")
            })
    };
    assert!(untouched());
    drop(owner);

    // The next start owns the database for as long as it asks the user, and tells
    // later launches about the question.
    let claimed = claim(TIMEOUT).expect("claim");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let asked = prepare_startup(&config, claimed, secrets, &diagnostics, &presenter);
    let Err(StartupFailed::HistoryUnreadable(history)) = asked else {
        panic!("the user must be asked first");
    };
    assert!(untouched());
    assert!(acquire(&db).is_none());
    assert!(refused_launch(&db, TIMEOUT).contains("waiting for your answer"));
    drop(history);
    assert!(acquire(&db).is_some());
}

#[test]
fn failed_start_gives_up_the_database_before_it_shows_the_error() {
    struct LockProbe<'a>(&'a Path, Mutex<Vec<bool>>);
    impl StartupErrorPresenter for LockProbe<'_> {
        fn present(&self, _: &StartupErrorReport) {
            self.1.lock().unwrap().push(acquire(self.0).is_some());
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    drop(open_store(&db));
    rusqlite::Connection::open(&db)
        .and_then(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (9999, 'x', 0)",
                [],
            )
        })
        .expect("newer schema");
    let config = CliConfig {
        db_path: Some(db.clone()),
        ..CliConfig::default()
    };
    let presenter = LockProbe(&db, Mutex::default());
    let diagnostics = Diagnostics::default();
    let claimed = claim_startup_database(&config, &OPEN_WINDOW, TIMEOUT, &diagnostics, &presenter)
        .expect("claim");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let result = prepare_startup(&config, claimed, secrets, &diagnostics, &presenter);
    assert!(matches!(result, Err(StartupFailed::Presented)));
    assert_eq!(*presenter.1.lock().unwrap(), [true]);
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
    let message = refused_launch(&db, Duration::from_millis(100));
    assert!(message.contains("already running"), "{message}");
}

#[test]
fn database_without_a_usable_lock_still_starts() {
    let starts_unguarded = |db: &Path| {
        let claim = claim_or_forward(db, &OPEN_WINDOW, TIMEOUT);
        matches!(claim, Ok(LaunchClaim::Primary(instance)) if instance.lock().is_none())
    };
    assert!(starts_unguarded(Path::new(":memory:")));

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("shale.db.lock")).unwrap();
    assert!(starts_unguarded(&dir.path().join("shale.db")));
}

/// Not a test of its own: the crash test runs this binary again with
/// [`CRASH_DB_ENV`] set to get an owner process it can kill.
#[test]
fn crash_owner_process() {
    let Some(db) = std::env::var_os(CRASH_DB_ENV) else {
        return;
    };
    let db = Path::new(&db);
    let owner = Owner::listen(claim_primary(db));
    owner.expect_forwarded(db, &OPEN_WINDOW);
    // The kill can arrive just after stdin is closed. A crash cleans up nothing.
    std::mem::forget(owner);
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
    let owner = Owner::listen(claim_primary(&db));
    assert!(started.elapsed() < Duration::from_secs(3));
    owner.expect_forwarded(&db, &QUICK_ASK);
}

/// Runs the real binary, which must exit before it opens SQLite or a window.
#[test]
fn quick_ask_binary_forwards_and_exits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let owner = Owner::listen(claim_primary(&db));
    // A binary that finds no owner opens a real window, so make sure that it will.
    owner.expect_forwarded(&db, &QUICK_ASK);

    let mut child = Command::new(env!("CARGO_BIN_EXE_shale"))
        .arg("--db")
        .arg(&db)
        .arg("--quick-ask")
        .env("SHALE_LOG_DIR", dir.path().join("logs"))
        .env("XDG_ACTIVATION_TOKEN", "from-the-compositor")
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
    let expected = LaunchRequest {
        kind: LaunchKind::QuickAsk,
        activation_token: cfg!(target_os = "linux")
            .then(|| ActivationToken::new("from-the-compositor").unwrap()),
        target: None,
    };
    assert_eq!(owner.shown.try_recv(), Ok(expected));
    assert!(
        !dir.path().join("logs").exists(),
        "the second instance must not write to the log of the first"
    );
    assert!(
        !db.exists(),
        "the second instance must not open the database"
    );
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
        let owner = Owner::listen(claim_primary(db));
        owner.expect_forwarded(db, &QUICK_ASK);
    }
    let kept = std::fs::read_to_string(dir.path().join("shale.db.sock")).unwrap();
    assert_eq!(kept, "keep me");
}

#[test]
fn url_and_file_binary_launches_forward_and_exit_without_opening_db() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("shale.db");
    let owner = Owner::listen(claim_primary(&db));

    // 1. shale:// URL handoff.
    let url = "shale://mcp/install?name=Docs&url=https%3A%2F%2Fmcp.example.com%2Fmcp";
    let mut url_child = Command::new(env!("CARGO_BIN_EXE_shale"))
        .arg("--db")
        .arg(&db)
        .arg(url)
        .env("SHALE_LOG_DIR", dir.path().join("logs"))
        .env("XDG_ACTIVATION_TOKEN", "url-token")
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn shale with URL");
    let status = wait_child_exit(&mut url_child, Duration::from_secs(30));
    assert!(status.success(), "url child failed: {status}");
    assert_eq!(
        owner.shown.try_recv(),
        Ok(LaunchRequest::open_url(
            url.to_owned(),
            cfg!(target_os = "linux").then(|| ActivationToken::new("url-token").unwrap()),
        ))
    );

    // 2. Relative document path handoff resolves against the caller's cwd.
    let export_file = dir.path().join("My Export.json");
    std::fs::write(&export_file, "[]").expect("write export file");
    let mut file_child = Command::new(env!("CARGO_BIN_EXE_shale"))
        .current_dir(dir.path())
        .arg("--db")
        .arg(&db)
        .arg("./My Export.json")
        .env("SHALE_LOG_DIR", dir.path().join("logs"))
        .env_remove("XDG_ACTIVATION_TOKEN")
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn shale with file");
    let status = wait_child_exit(&mut file_child, Duration::from_secs(30));
    assert!(status.success(), "file child failed: {status}");
    let expected_dir = if cfg!(target_os = "windows") {
        dir.path().to_path_buf()
    } else {
        dir.path().canonicalize().expect("canonicalize tempdir")
    };
    let expected_path = expected_dir
        .join("My Export.json")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        owner.shown.try_recv(),
        Ok(LaunchRequest::import_file(expected_path, None))
    );

    // Neither handoff touched logs or SQLite.
    assert!(!dir.path().join("logs").exists());
    assert!(!db.exists());
}

fn wait_child_exit(child: &mut std::process::Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the second instance kept running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
