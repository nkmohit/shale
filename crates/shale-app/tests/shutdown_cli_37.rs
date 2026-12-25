//! Regression tests for Issue #37:
//! - Deterministic clean shutdown + SQLite WAL `PRAGMA wal_checkpoint(TRUNCATE)`
//! - Non-blocking OS keychain probe (`DeferredSecretStore`) & volatile fallback warnings
//! - Unified default DB path & strict CLI `--db` validation + exit codes
//! - Corrupt/unreadable SQLite startup quarantine recovery
//! - Cross-platform RSS parsing and dynamic OS page size handling

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use shale_app::cli::shared_folder_warning;
use shale_app::cli::{
    DamagedDatabaseError, adjust_event_for_secret_status, integrity_check_notification,
    open_store_accepting_history_loss, open_store_with_recovery, validate_db_path_arg,
};
#[cfg(target_os = "linux")]
use shale_app::rss::sample_process_rss_bytes;
use shale_app::rss::{
    format_rss_mb, parse_proc_statm_rss, parse_proc_status_vm_rss, query_os_page_size,
};
use shale_app::{CliAction, CliConfig, EngineConfig, ShaleEngine, default_db_path, parse_args};
use shale_core::{
    AppCommand, Conversation, CoreEvent, Message, NotificationLevel, SecretKey, SecretStore,
    late_keychain_note,
};
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, DeferredSecretStore, IntegrityCheckOutcome,
    LAST_INTEGRITY_CHECK_SETTING_KEY, SecretBackendStatus, checkpoint_store_wal,
    is_corrupt_store_error, quick_check_store, run_throttled_integrity_check,
};
use shale_store::{MemorySecretStore, Store, StoreError};
use tempfile::tempdir;

#[test]
fn clean_engine_shutdown_drains_tasks_and_truncates_wal() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("wal_shutdown.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    let opened = open_store_with_recovery(&db_path, Arc::clone(&secrets)).expect("open store");
    assert!(opened.recovery_notice.is_none());
    let store = opened.store;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let cfg = EngineConfig {
        auto_detect_local: false,
        rss_poll_interval: Duration::from_secs(60),
        ..EngineConfig::default()
    };
    let (handle, mut event_rx) =
        ShaleEngine::spawn_on(runtime.handle(), Arc::clone(&store), secrets, cfg);

    // Trigger real writes through the engine so SQLite writes WAL frames.
    handle
        .send(AppCommand::CreateConversation {
            title: Some("Persisted Across Clean Shutdown".to_owned()),
            folder_id: None,
            preset_id: None,
            request_id: None,
        })
        .expect("send CreateConversation");

    let created_id = runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(CoreEvent::ConversationCreated { tree, .. })) =
                tokio::time::timeout(Duration::from_millis(200), event_rx.recv()).await
                && tree.conversation().title == "Persisted Across Clean Shutdown"
            {
                return Some(tree.conversation().id);
            }
        }
        None
    });
    let created_id = created_id.expect("engine should emit ConversationCreated");

    let msg = Message::user(created_id, None, "WAL durability check message");
    store.insert_message(&msg).expect("insert message");

    // 1. Signal engine shutdown without prematurely killing the runtime.
    handle.shutdown();

    // 2. Verify all engine tasks drain cleanly back to strong_count == 1.
    let drained = runtime.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if Arc::strong_count(&store) == 1 {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    });
    assert!(
        drained,
        "engine tasks must drain cleanly after shutdown signal (refs={})",
        Arc::strong_count(&store)
    );
    drop(event_rx);

    // 3. Shutdown runtime and run explicit PRAGMA wal_checkpoint(TRUNCATE).
    runtime.shutdown_timeout(Duration::from_secs(2));
    let report = checkpoint_store_wal(&store).expect("wal checkpoint should succeed");
    assert_eq!(report.busy, 0, "checkpoint must not be blocked by readers");

    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));
    if wal_path.exists() {
        let wal_len = fs::metadata(&wal_path).expect("stat wal").len();
        assert_eq!(
            wal_len, 0,
            "WAL file should be truncated to 0 bytes after TRUNCATE checkpoint"
        );
    }

    drop(store);

    // 4. Reopen and verify all writes survived cleanly.
    let reopened = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("reopen store");
    assert!(
        reopened
            .conversation_exists(created_id)
            .expect("check exists")
    );
    let loaded = reopened.get_message(msg.id).expect("load message");
    assert_eq!(loaded.content, "WAL durability check message");
}

#[test]
fn checkpoint_store_wal_is_noop_for_in_memory_store() {
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");
    let report = checkpoint_store_wal(&store).expect("checkpoint in-memory");
    assert_eq!(report.busy, 0);
    assert_eq!(report.log_frames, 0);
    assert_eq!(report.checkpointed_frames, 0);
    quick_check_store(&store).expect("quick_check in-memory");
}

#[test]
fn deferred_secret_store_never_blocks_startup_and_falls_back_on_timeout() {
    let start = Instant::now();
    let deferred = DeferredSecretStore::from_probe_fn(Duration::from_millis(80), || {
        thread::sleep(Duration::from_secs(2));
        Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
    });
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "spawning keychain probe must not block caller thread"
    );
    assert!(
        deferred.try_status().is_none(),
        "probe should still be pending immediately after spawn"
    );

    let status = deferred.wait_status();
    assert!(status.is_volatile());
    assert!(!status.is_persistent());
    let reason = status.fallback_reason().expect("timeout fallback reason");
    assert!(
        reason.contains("timed out"),
        "expected timeout reason, got: {reason}"
    );
    let warning = status.warning_message().expect("volatile warning");
    assert!(warning.contains("volatile memory"));
    assert!(warning.contains("OPENAI_API_KEY"));

    // Credentials still work transparently in session-only volatile fallback.
    let secret = SecretKey::new("sk-session-only-test-token");
    deferred.set("openai", &secret).expect("set in fallback");
    assert_eq!(
        deferred
            .get("openai")
            .expect("get from fallback")
            .expect("present")
            .expose(),
        "sk-session-only-test-token"
    );
    assert!(!format!("{deferred:?}").contains("sk-session-only-test-token"));
}

#[test]
fn deferred_secret_store_reports_keychain_and_volatile_statuses_accurately() {
    let ok_store = DeferredSecretStore::from_probe_fn(Duration::from_secs(1), || {
        Ok(Arc::new(MemorySecretStore::new()) as Arc<dyn SecretStore>)
    });
    assert_eq!(ok_store.wait_status(), SecretBackendStatus::Keychain);
    assert!(ok_store.wait_status().is_persistent());
    assert!(ok_store.wait_status().warning_message().is_none());

    let fail_store = DeferredSecretStore::from_probe_fn(Duration::from_secs(1), || {
        Err(StoreError::SecretStore(
            "no D-Bus secret service".to_owned(),
        ))
    });
    let status = fail_store.wait_status();
    assert!(status.is_volatile());
    assert_eq!(
        status.fallback_reason(),
        Some("secret store error: no D-Bus secret service")
    );
}

#[test]
fn volatile_secret_backend_rewrites_api_key_removed_toast() {
    let volatile_status = SecretBackendStatus::VolatileMemory {
        reason: "headless linux".to_owned(),
    };
    // Removing a key cannot delete one that is in the unreachable keychain.
    let removed = CoreEvent::Notification {
        level: NotificationLevel::Info,
        title: "API Key Removed".to_owned(),
        message: "Removed credential for OpenAI from secret store.".to_owned(),
    };
    match adjust_event_for_secret_status(removed.clone(), Some(&volatile_status)) {
        CoreEvent::Notification { message, .. } => {
            assert!(message.contains("cannot be deleted now"), "{message}");
            // A late answer of the keychain still deletes it.
            assert!(message.contains(late_keychain_note!()), "{message}");
        }
        other => panic!("expected Notification, got {other:?}"),
    }
    assert_eq!(
        adjust_event_for_secret_status(removed.clone(), Some(&SecretBackendStatus::Keychain)),
        removed
    );

    // Unrelated notifications are untouched even in volatile mode.
    let unrelated = CoreEvent::Notification {
        level: NotificationLevel::Success,
        title: "Export Complete".to_owned(),
        message: "Saved conversation.".to_owned(),
    };
    assert_eq!(
        adjust_event_for_secret_status(unrelated.clone(), Some(&volatile_status)),
        unrelated
    );

    // secret_store_status_event communicates volatile vs keychain status directly to the UI.
    assert_eq!(
        shale_app::cli::secret_store_status_event(&volatile_status),
        CoreEvent::SecretStoreStatusChanged {
            volatile: true,
            reason: Some("headless linux".to_owned()),
        }
    );
    assert_eq!(
        shale_app::cli::secret_store_status_event(&SecretBackendStatus::Keychain),
        CoreEvent::SecretStoreStatusChanged {
            volatile: false,
            reason: None,
        }
    );
}

#[test]
fn default_db_path_matches_shale_store_consistently() {
    assert_eq!(default_db_path(), shale_store::db::default_db_path());
    let cfg = CliConfig::default();
    if let Some(store_default) = shale_store::db::default_db_path() {
        assert_eq!(cfg.resolved_db_path(), store_default);
    }
}

#[test]
fn cli_db_validation_rejects_flags_whitespace_and_directories() {
    let dir = tempdir().expect("create tempdir");
    let dir_str = dir.path().to_str().expect("utf8 tempdir");

    // Existing directory must be rejected.
    assert!(parse_args(["--db", dir_str]).is_err());
    assert!(parse_args([format!("--db={dir_str}")]).is_err());

    // Flag tokens, whitespace-only, NUL bytes, and directory markers must fail.
    for bad in [
        "",
        "   ",
        "\t\n",
        "--quick-ask",
        "--demo-seed",
        "-h",
        "-V",
        "-",
        ".",
        "..",
        "/tmp/dir/",
        "C:\\temp\\",
        "bad\0file.db",
    ] {
        assert!(
            validate_db_path_arg(bad).is_err(),
            "expected `{bad:?}` to be rejected"
        );
    }

    // File whose parent is an existing regular file must be rejected.
    let regular_file = dir.path().join("not_a_dir");
    fs::write(&regular_file, b"hello").expect("write regular file");
    let impossible_child = regular_file.join("shale.db");
    assert!(
        parse_args(["--db", impossible_child.to_str().expect("utf8")]).is_err(),
        "non-directory parent must be rejected"
    );

    // Valid paths including `:memory:` and explicit `./-prefixed` filenames succeed.
    assert_eq!(
        parse_args(["--db", ":memory:"]),
        Ok(CliAction::Run(CliConfig {
            db_path: Some(PathBuf::from(":memory:")),
            quick_ask: false,
            demo_seed: false,
            bench_latency_out: None,
            open_targets: Vec::new(),
        }))
    );
    let valid_file = dir.path().join("custom.db");
    assert_eq!(
        parse_args(["--db", valid_file.to_str().expect("utf8")]),
        Ok(CliAction::Run(CliConfig {
            db_path: Some(valid_file),
            quick_ask: false,
            demo_seed: false,
            bench_latency_out: None,
            open_targets: Vec::new(),
        }))
    );
    assert!(validate_db_path_arg("./-dashed.db").is_ok());
}

#[test]
fn shale_binary_cli_exit_codes_for_help_version_and_invalid_db() {
    let bin = env!("CARGO_BIN_EXE_shale");
    let dir = tempdir().expect("create tempdir");

    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("USAGE:"));

    let version = Command::new(bin)
        .arg("--version")
        .output()
        .expect("run --version");
    assert_eq!(version.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&version.stdout).contains("shale "));

    let flag_db = Command::new(bin)
        .args(["--db", "--quick-ask"])
        .output()
        .expect("run --db --quick-ask");
    assert_eq!(flag_db.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&flag_db.stderr).contains("flag"),
        "stderr: {}",
        String::from_utf8_lossy(&flag_db.stderr)
    );

    let blank_db = Command::new(bin)
        .args(["--db", "   "])
        .output()
        .expect("run --db blank");
    assert_eq!(blank_db.status.code(), Some(2));

    let dir_db = Command::new(bin)
        .args(["--db", dir.path().to_str().expect("utf8")])
        .output()
        .expect("run --db <dir>");
    assert_eq!(dir_db.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&dir_db.stderr).contains("directory"),
        "stderr: {}",
        String::from_utf8_lossy(&dir_db.stderr)
    );

    let unknown = Command::new(bin)
        .arg("--definitely-unknown")
        .output()
        .expect("run unknown flag");
    assert_eq!(unknown.status.code(), Some(2));
}

#[test]
fn corrupt_database_is_quarantined_with_sidecars_and_fresh_db_initialized() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("shale.db");
    let wal_path = dir.path().join("shale.db-wal");
    let shm_path = dir.path().join("shale.db-shm");

    let garbage = b"not a valid sqlite database payload -- corrupt header!";
    fs::write(&db_path, garbage).expect("write corrupt db");
    fs::write(&wal_path, b"stale wal bytes").expect("write stale wal");
    fs::write(&shm_path, b"stale shm bytes").expect("write stale shm");

    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    // Nothing can be salvaged from garbage, so the user has to agree first.
    let refused = open_store_with_recovery(&db_path, Arc::clone(&secrets))
        .err()
        .expect("must not silently start with an empty database");
    assert!(refused.is::<DamagedDatabaseError>());
    assert_eq!(fs::read(&db_path).expect("read corrupt db"), garbage);

    let opened = open_store_accepting_history_loss(&db_path, secrets).expect("recover corrupt db");

    let notice = opened
        .recovery_notice
        .expect("recovery notice must be emitted");
    assert_eq!(notice.original_path, db_path);
    assert!(notice.quarantine_path.exists());
    assert_eq!(
        fs::read(&notice.quarantine_path).expect("read quarantine backup"),
        garbage,
        "quarantine backup must preserve original corrupt bytes"
    );

    let q_wal = PathBuf::from(format!("{}-wal", notice.quarantine_path.display()));
    let q_shm = PathBuf::from(format!("{}-shm", notice.quarantine_path.display()));
    assert!(q_wal.exists(), "WAL sidecar should be moved with backup");
    assert!(q_shm.exists(), "SHM sidecar should be moved with backup");

    let msg = notice.notification_message();
    assert!(msg.contains("quarantined"));
    assert!(msg.contains(&notice.quarantine_path.display().to_string()));

    // Fresh DB is completely operational and passes quick_check.
    quick_check_store(&opened.store).expect("fresh db quick_check");
    let conv = Conversation::new("Post-Recovery Chat");
    opened
        .store
        .create_conversation(&conv)
        .expect("create conversation in fresh db");
    assert!(
        opened
            .store
            .conversation_exists(conv.id)
            .expect("check conversation")
    );
}

#[cfg(unix)]
#[test]
fn quarantined_database_files_are_readable_only_by_the_owner() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempdir().expect("create tempdir");
    // A folder that others can read, so only the file modes protect the contents.
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("open folder");
    let db_path = dir.path().join("work.db");
    for suffix in ["", "-wal", "-shm"] {
        let file = PathBuf::from(format!("{}{suffix}", db_path.display()));
        fs::write(&file, b"damaged database contents").expect("write damaged file");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("widen file");
    }

    let opened = open_store_accepting_history_loss(&db_path, Arc::new(MemorySecretStore::new()))
        .expect("recover damaged database");
    let quarantine_path = opened.recovery_notice.expect("notice").quarantine_path;

    for base in [&db_path, &quarantine_path] {
        for suffix in ["", "-wal", "-shm"] {
            let file = PathBuf::from(format!("{}{suffix}", base.display()));
            let mode = fs::metadata(&file)
                .expect("database file exists")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    }
}

#[cfg(unix)]
#[test]
fn shared_folder_warning_only_when_others_can_write() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempdir().expect("create tempdir");
    let folder = dir.path().join("team");
    fs::create_dir(&folder).expect("create folder");
    let db_path = folder.join("work.db");

    for (mode, expect_warning) in [
        (0o700, false),
        (0o755, false),
        (0o1777, false),
        (0o777, true),
    ] {
        fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).expect("set folder mode");
        let _opened = open_store_with_recovery(&db_path, Arc::new(MemorySecretStore::new()))
            .expect("open store");
        let warning = shared_folder_warning(&db_path);
        assert_eq!(warning.is_some(), expect_warning, "folder mode {mode:o}");
        if let Some(message) = warning {
            assert!(message.contains(&folder.display().to_string()));
        }
    }
    assert_eq!(shared_folder_warning(&PathBuf::from(":memory:")), None);
}

#[test]
fn open_store_with_recovery_rejects_directory_without_mutating_it() {
    let dir = tempdir().expect("create tempdir");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let err = open_store_with_recovery(dir.path(), secrets)
        .err()
        .expect("directory path must fail");
    assert!(err.to_string().contains("directory"));
    assert!(dir.path().is_dir());
}

#[test]
fn is_corrupt_store_error_classifies_corrupt_vs_io_errors() {
    let dir = tempdir().expect("create tempdir");
    let not_a_db_path = dir.path().join("not_a_db.sqlite");
    fs::write(&not_a_db_path, b"not a sqlite file").expect("write garbage file");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let sqlite_err = Store::open(&not_a_db_path, secrets)
        .expect_err("opening garbage file must fail with SQLITE_NOTADB");
    assert!(is_corrupt_store_error(&sqlite_err));

    // Domain decoding / quick_check complaints, schema-too-new, and I/O errors
    // must never trigger destructive database quarantine.
    let domain_corrupt = StoreError::Corrupt {
        context: "test",
        reason: "bad row".to_owned(),
    };
    assert!(!is_corrupt_store_error(&domain_corrupt));

    let schema_too_new = StoreError::SchemaTooNew {
        found: 99,
        supported: 4,
    };
    assert!(!is_corrupt_store_error(&schema_too_new));

    let io_err = StoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "denied",
    ));
    assert!(!is_corrupt_store_error(&io_err));
}

#[test]
fn rss_parsing_handles_units_and_non_4k_page_sizes() {
    assert_eq!(
        parse_proc_status_vm_rss("Name:\tshale\nVmRSS:\t 40960 kB\n"),
        Some(40_960 * 1024)
    );
    assert_eq!(
        parse_proc_status_vm_rss("VmRSS:\t 512 KiB\n"),
        Some(512 * 1024)
    );
    assert_eq!(
        parse_proc_status_vm_rss("VmRSS:\t 42 MB\n"),
        Some(42 * 1024 * 1024)
    );
    assert_eq!(parse_proc_status_vm_rss("VmRSS:\t 1024 B\n"), Some(1024));
    assert_eq!(parse_proc_status_vm_rss("VmRSS:\t 0 kB\n"), None);
    assert_eq!(parse_proc_status_vm_rss("VmRSS:\t 100 invalid\n"), None);

    // Verify 4 KiB, 16 KiB (ARM64 Linux / Apple Silicon), and 64 KiB page sizes.
    assert_eq!(
        parse_proc_statm_rss("20000 1000 500 0 0 0 0", 4096),
        Some(4_096_000)
    );
    assert_eq!(
        parse_proc_statm_rss("20000 1000 500 0 0 0 0", 16_384),
        Some(16_384_000)
    );
    assert_eq!(
        parse_proc_statm_rss("20000 1000 500 0 0 0 0", 65_536),
        Some(65_536_000)
    );
    assert_eq!(parse_proc_statm_rss("20000 1000", 0), None);
    assert_eq!(parse_proc_statm_rss("20000 0", 4096), None);

    let os_page = query_os_page_size();
    assert!(os_page >= 4096 && os_page.is_power_of_two());

    assert_eq!(format_rss_mb(0), "-- MB");
    assert_eq!(format_rss_mb(64 * 1024 * 1024), "64 MB");

    #[cfg(target_os = "linux")]
    {
        let rss = sample_process_rss_bytes().expect("live linux rss");
        assert!(rss > 1024 * 1024, "expected > 1 MiB RSS, got {rss}");
    }
}

#[test]
fn open_store_with_recovery_supports_in_memory_marker() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let opened =
        open_store_with_recovery(std::path::Path::new(":memory:"), secrets).expect("open :memory:");
    assert!(opened.recovery_notice.is_none());
    assert!(opened.store.path().is_none());
}

#[test]
fn corrupt_btree_interior_detected_by_quick_check_and_quarantined() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("interior_corrupt.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    {
        let store = Store::open(&db_path, Arc::clone(&secrets)).expect("create healthy db");
        for i in 0..20 {
            let conv = Conversation::new(format!("Seed chat {i}"));
            store.create_conversation(&conv).expect("seed conv");
        }
        checkpoint_store_wal(&store).expect("checkpoint");
    }

    // Corrupt interior B-tree pages while preserving the 100-byte SQLite header
    // magic so PRAGMA quick_check / SQLite B-tree validation catches it. Page 2
    // of an auto-vacuum database is the pointer map, so the first B-tree page
    // after the schema is page 3.
    let mut raw = fs::read(&db_path).expect("read db");
    assert!(raw.len() > 12288, "expected multi-page sqlite db");
    for byte in &mut raw[8192..12288] {
        *byte = 0xFF;
    }
    fs::write(&db_path, &raw).expect("write corrupted interior db");

    let opened = open_store_with_recovery(&db_path, secrets).expect("quarantine interior corrupt");
    let notice = opened
        .recovery_notice
        .expect("interior corruption must trigger quarantine recovery");
    assert!(notice.quarantine_path.exists());
    quick_check_store(&opened.store).expect("fresh replacement db is healthy");
}

#[cfg(unix)]
#[test]
fn unreadable_database_returns_error_without_quarantining() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("unreadable.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    {
        let _store = Store::open(&db_path, Arc::clone(&secrets)).expect("create db");
    }

    // Remove all permissions so opening fails with permission error, not corruption.
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");

    let result = open_store_with_recovery(&db_path, secrets);

    // Restore permissions before asserting so tempdir cleanup always succeeds.
    let _ = fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600));

    // When running as root inside some containers chmod 000 can still be opened;
    // only assert failure when the OS actually denied access.
    if let Err(err) = result {
        assert!(
            db_path.exists(),
            "permission error must NOT quarantine/move the user's database"
        );
        assert!(
            err.to_string().contains("cannot open database"),
            "expected clear recovery guidance, got: {err}"
        );
    }
}

#[test]
fn startup_open_skips_full_db_quick_check_and_background_check_does_not_quarantine() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("deferred_check.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    {
        let store = Store::open(&db_path, Arc::clone(&secrets)).expect("create store");
        let conv = Conversation::new("Seeded History");
        store.create_conversation(&conv).expect("create conv");
        let payload = "y".repeat(2048);
        for i in 0..40 {
            let msg = Message::user(conv.id, None, format!("row {i} {payload}"));
            store.insert_message(&msg).expect("insert msg");
        }
        checkpoint_store_wal(&store).expect("checkpoint wal");
    }

    // Corrupt only the final 4 KiB page (message payload, untouched by Store::open)
    // while keeping the SQLite header, schema, and settings pages valid.
    let mut raw = fs::read(&db_path).expect("read db");
    let len = raw.len();
    assert!(len >= 32 * 1024, "expected multi-page db, got {len} bytes");
    for byte in &mut raw[len - 4096..len] {
        *byte = 0xFF;
    }
    fs::write(&db_path, &raw).expect("write corrupted tail page");

    // Startup must rely on header + Store::open only (no synchronous quick_check
    // and no silent quarantine of the database).
    let opened = open_store_with_recovery(&db_path, secrets)
        .expect("startup open should not run quick_check");
    assert!(
        opened.recovery_notice.is_none(),
        "startup must not quarantine DB when Store::open succeeds"
    );
    assert!(
        opened
            .store
            .get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)
            .expect("read setting")
            .is_none(),
        "startup must not execute the background quick_check"
    );
    let quarantined_files: Vec<_> = fs::read_dir(dir.path())
        .expect("read tempdir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".corrupt."))
        .collect();
    assert!(
        quarantined_files.is_empty(),
        "no quarantine backup should be created"
    );

    // Background throttled check detects the tail corruption, attempts REINDEX /
    // FTS rebuild, and surfaces a warning without moving or deleting the DB.
    let outcome = run_throttled_integrity_check(
        &opened.store,
        1_700_000_000,
        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
    )
    .expect("background integrity check");
    assert!(
        matches!(outcome, IntegrityCheckOutcome::NeedsUserAttention { .. }),
        "expected NeedsUserAttention, got {outcome:?}"
    );
    assert!(db_path.exists());

    let notification = integrity_check_notification(&db_path, &outcome)
        .expect("NeedsUserAttention must produce a user-facing notification");
    match notification {
        CoreEvent::Notification {
            level,
            title,
            message,
        } => {
            assert_eq!(level, NotificationLevel::Warning);
            assert_eq!(title, "Database Integrity Warning");
            assert!(message.contains("not been moved"));
        }
        other => panic!("expected Notification event, got {other:?}"),
    }
}

#[test]
fn integrity_check_notification_maps_all_outcomes() {
    let db_path = PathBuf::from("/tmp/example-shale.db");
    assert!(integrity_check_notification(&db_path, &IntegrityCheckOutcome::Skipped).is_none());
    assert!(integrity_check_notification(&db_path, &IntegrityCheckOutcome::Healthy).is_none());

    let repaired = integrity_check_notification(
        &db_path,
        &IntegrityCheckOutcome::Repaired {
            initial_finding: "index mismatch".to_owned(),
        },
    )
    .expect("repaired emits info notification");
    assert!(matches!(
        repaired,
        CoreEvent::Notification {
            level: NotificationLevel::Info,
            ..
        }
    ));

    let attention = integrity_check_notification(
        &db_path,
        &IntegrityCheckOutcome::NeedsUserAttention {
            detail: "corrupt page".to_owned(),
        },
    )
    .expect("unresolved finding emits warning notification");
    assert!(matches!(
        attention,
        CoreEvent::Notification {
            level: NotificationLevel::Warning,
            ..
        }
    ));
}
