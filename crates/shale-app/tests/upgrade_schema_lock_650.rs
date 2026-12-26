//! Regression tests for issue #650: version-aware single-instance takeover
//! and runtime schema-change detection.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use shale_app::{
    EngineConfig, ForwardedLaunch, InstanceLock, InstanceVersion, LaunchClaim, LaunchKind,
    LaunchRequest, RunningInstance, ShaleEngine, claim_or_forward_with_version,
    forward_to_running_with_version,
};
use shale_core::{AppCommand, CoreEvent, SecretStore};
use shale_store::{MemorySecretStore, Store};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(5);
const OPEN_WINDOW: LaunchRequest = LaunchRequest::new(LaunchKind::OpenWindow);

fn ver(app: &str, schema: i64) -> InstanceVersion {
    InstanceVersion {
        app_version: app.to_owned(),
        schema_version: schema,
    }
}

fn claim_primary(db: &Path, version: &InstanceVersion) -> RunningInstance {
    match claim_or_forward_with_version(db, &OPEN_WINDOW, version, TIMEOUT).expect("claim") {
        LaunchClaim::Primary(instance) if instance.lock().is_some() => instance,
        other => panic!("expected primary ownership, got {other:?}"),
    }
}

fn serve_accepting(
    instance: &RunningInstance,
) -> (CancellationToken, std::sync::mpsc::Receiver<LaunchRequest>) {
    let ui_stop = CancellationToken::new();
    let (tx, mut launches) = mpsc::channel::<ForwardedLaunch>(8);
    let (shown_tx, shown) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Some(launch) = launches.blocking_recv() {
            let _ = shown_tx.send(launch.request().clone());
            launch.confirm_shown();
        }
    });
    instance.serve(tx, ui_stop.clone());
    (ui_stop, shown)
}

#[test]
fn newer_app_version_asks_older_owner_to_quit_and_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let old = claim_primary(&db, &ver("0.1.0", 25));
    let (_ui_stop, shown) = serve_accepting(&old);
    let quit_requested = old.quit_requested();

    let old_exit = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(TIMEOUT, quit_requested.cancelled())
                .await
                .expect("older owner must receive quit request");
        });
        drop(old);
    });

    let newer = ver("0.2.0", 25);
    assert!(
        !forward_to_running_with_version(&db, &OPEN_WINDOW, &newer, TIMEOUT).unwrap(),
        "newer launch must not forward to an older running instance"
    );
    let next = claim_primary(&db, &newer);
    old_exit.join().unwrap();
    assert!(
        shown.try_recv().is_err(),
        "older instance must not open a window"
    );
    assert_eq!(next.version(), &newer);
}

#[test]
fn same_app_version_with_newer_schema_asks_older_owner_to_quit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let old = claim_primary(&db, &ver("0.1.0", 25));
    let (_ui_stop, _shown) = serve_accepting(&old);
    let quit_requested = old.quit_requested();

    let old_exit = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            tokio::time::timeout(TIMEOUT, quit_requested.cancelled())
                .await
                .expect("owner with older schema must receive quit request");
        });
        drop(old);
    });

    let next = claim_primary(&db, &ver("0.1.0", 26));
    old_exit.join().unwrap();
    assert_eq!(next.version().schema_version, 26);
}

#[test]
fn older_client_forwards_to_newer_owner_without_requesting_quit() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let newer = claim_primary(&db, &ver("0.2.0", 26));
    let (_ui_stop, shown) = serve_accepting(&newer);

    let claim = claim_or_forward_with_version(&db, &OPEN_WINDOW, &ver("0.1.0", 25), TIMEOUT)
        .expect("claim_or_forward");
    assert!(matches!(claim, LaunchClaim::Forwarded));
    assert_eq!(shown.try_recv(), Ok(OPEN_WINDOW));
    assert!(!newer.quit_requested().is_cancelled());
}

#[cfg(unix)]
#[test]
fn replace_request_declines_non_newer_and_respects_startup_and_asking_user() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;

    let send = |db: &Path, line: &str| {
        let mut sock = UnixStream::connect(db.with_file_name("shale.db.sock")).unwrap();
        sock.set_read_timeout(Some(TIMEOUT)).unwrap();
        sock.write_all(line.as_bytes()).unwrap();
        sock.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        sock.read_to_string(&mut reply).unwrap();
        reply
    };

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let owner = claim_primary(&db, &ver("0.2.0", 26));
    // Wait until the listener thread has bound the socket.
    let deadline = Instant::now() + TIMEOUT;
    while !dir.path().join("shale.db.sock").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(send(&db, "version\n"), "version 0.2.0 26\n");
    assert_eq!(send(&db, "replace 0.3.0 26\n"), "starting\n");
    assert!(!owner.quit_requested().is_cancelled());

    owner.set_asking_user();
    assert_eq!(send(&db, "replace 0.3.0 26\n"), "asking-user\n");
    assert!(!owner.quit_requested().is_cancelled());

    let (_ui_stop, _shown) = serve_accepting(&owner);
    assert_eq!(send(&db, "replace 0.2.0 26\n"), "declined\n");
    assert_eq!(send(&db, "replace 0.1.0 99\n"), "declined\n");
    assert!(!owner.quit_requested().is_cancelled());

    assert_eq!(send(&db, "replace 0.2.0 27\n"), "quitting\n");
    assert!(owner.quit_requested().is_cancelled());
}

#[cfg(unix)]
#[test]
fn unversioned_live_owner_is_refused_without_migrating_or_forwarding() {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("shale.db");
    let _lock = InstanceLock::try_acquire(&db).unwrap().expect("lock");
    let listener = UnixListener::bind(dir.path().join("shale.db.sock")).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_worker = std::sync::Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_worker.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 64];
                let _ = stream.read(&mut buf);
                // Simulate a pre-versioning owner that closes unknown lines without replying.
                let _ = stream.flush();
                drop(stream);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    });

    assert!(
        !forward_to_running_with_version(&db, &OPEN_WINDOW, &ver("0.2.0", 26), TIMEOUT).unwrap()
    );
    let err = claim_or_forward_with_version(
        &db,
        &OPEN_WINDOW,
        &ver("0.2.0", 26),
        Duration::from_millis(200),
    )
    .expect_err("must refuse unversioned owner");
    assert!(
        err.to_string()
            .contains("did not respond to the version check"),
        "{err}"
    );
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    server.join().unwrap();
}

#[tokio::test]
async fn engine_emits_schema_changed_underneath_once_on_focus_check() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("engine_schema.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db, Arc::clone(&secrets)).unwrap());
    let config = EngineConfig {
        auto_detect_local: false,
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    };
    let (handle, mut rx) =
        ShaleEngine::spawn_on(&tokio::runtime::Handle::current(), store, secrets, config);

    let supported = shale_store::migrations::latest_version();
    let found = supported + 1;
    let conn_b = rusqlite::Connection::open(&db).unwrap();
    conn_b
        .execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, 'future', 0)",
            [found],
        )
        .unwrap();
    drop(conn_b);

    handle.send(AppCommand::CheckDatabaseSchema).unwrap();
    handle.send(AppCommand::CheckDatabaseSchema).unwrap();

    let mut seen = 0usize;
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            Ok(Some(CoreEvent::SchemaChangedUnderneath {
                found: f,
                supported: s,
            })) => {
                assert_eq!((f, s), (found, supported));
                seen += 1;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                if seen > 0 {
                    break;
                }
            }
        }
    }
    assert_eq!(
        seen, 1,
        "expected exactly one SchemaChangedUnderneath event"
    );
    handle.shutdown_and_wait().await;
}
