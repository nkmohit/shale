//! Integration tests for Issue #305:
//! - Quiescent SQLite backup via `VACUUM INTO` (`Store::backup_to_path`),
//!   including active WAL traffic and uncheckpointed WAL frames
//! - Backup integrity verification (`verify_backup_file` + `PRAGMA quick_check(1)`)
//! - Verified atomic restore (`restore_database_from_backup`), pre-restore
//!   quarantine backup, stale `-wal`/`-shm` cleanup, and symlink/corruption guards

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::{Connection, OpenFlags};
use shale_core::{Conversation, Message, SecretStore};
use shale_store::{
    MemorySecretStore, Store, StoreError, restore_database_from_backup, verify_backup_file,
};
use tempfile::tempdir;

fn sidecar_path(db_path: &std::path::Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

#[test]
fn backup_captures_uncheckpointed_wal_frames_under_active_wal_traffic() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("active_wal.db");
    let backup_path = dir.path().join("quiescent_backup.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets).expect("open store"));

    // Pin an open read-only snapshot on a separate connection so SQLite cannot
    // checkpoint subsequent WAL writes into the main database file.
    let wal_pinner = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open wal pinner");
    wal_pinner
        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM conversations;")
        .expect("begin pinned read snapshot");

    // Seed conversations and messages that remain exclusively in the -wal file.
    let conv = Conversation::new("Uncheckpointed WAL Thread");
    store.create_conversation(&conv).expect("create conv");
    let mut expected_ids = Vec::new();
    for i in 0..25 {
        let msg = Message::user(
            conv.id,
            None,
            format!("wal_frame_marker_{i} uncheckpointed content"),
        );
        expected_ids.push(msg.id);
        store.insert_message(&msg).expect("insert msg");
    }
    store
        .set_setting("wal_backup_marker", "committed_in_wal")
        .expect("set setting");

    let wal_path = sidecar_path(&db_path, "-wal");
    let wal_len = fs::metadata(&wal_path)
        .expect("WAL sidecar should exist while reader pins snapshot")
        .len();
    assert!(
        wal_len > 0,
        "expected non-empty -wal file before backup, got {wal_len} bytes"
    );

    // Run concurrent WAL write traffic on a background thread while taking the
    // quiescent backup to verify snapshot consistency without SQLITE_BUSY/corrupt output.
    let barrier = Arc::new(Barrier::new(2));
    let writer_store = Arc::clone(&store);
    let writer_barrier = Arc::clone(&barrier);
    let conv_id = conv.id;
    let writer = thread::spawn(move || {
        writer_barrier.wait();
        for i in 0..20 {
            let msg = Message::user(conv_id, None, format!("concurrent_wal_write_{i}"));
            writer_store
                .insert_message(&msg)
                .expect("concurrent WAL insert");
        }
    });

    barrier.wait();
    let report = store
        .backup_to_path(&backup_path)
        .expect("quiescent backup under active WAL traffic must succeed");
    writer.join().expect("writer thread joined");
    wal_pinner.execute_batch("COMMIT;").expect("release pinner");

    assert_eq!(report.destination, backup_path);
    assert!(report.bytes > 0);
    assert_eq!(report.schema_version, store.schema_version().unwrap());

    // Backup must be standalone (no -wal/-shm sidecars required) and pass verification.
    assert!(!sidecar_path(&backup_path, "-wal").exists());
    assert!(!sidecar_path(&backup_path, "-shm").exists());
    let verified = verify_backup_file(&backup_path).expect("verify backup file");
    assert_eq!(verified.bytes, report.bytes);
    assert_eq!(verified.schema_version, report.schema_version);

    // Open the standalone backup independently and confirm every pre-backup
    // uncheckpointed WAL row and FTS5 entry survived intact.
    let backup_store =
        Store::open(&backup_path, Arc::new(MemorySecretStore::new())).expect("open backup store");
    assert!(backup_store.conversation_exists(conv.id).unwrap());
    assert_eq!(
        backup_store.get_setting("wal_backup_marker").unwrap(),
        Some("committed_in_wal".to_owned())
    );
    for id in expected_ids {
        assert!(
            backup_store.get_message(id).is_ok(),
            "missing message {id} from uncheckpointed WAL backup"
        );
    }
    let (hits, _) = backup_store
        .search_messages("wal_frame_marker_24", 10)
        .expect("FTS5 search on backup");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, conv.id);
}

#[test]
fn backup_works_for_in_memory_store_and_creates_missing_parent_dirs() {
    let dir = tempdir().expect("create tempdir");
    let nested_backup = dir.path().join("backups").join("nested").join("memory.db");
    let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).expect("in-memory store");

    let conv = Conversation::new("In-Memory Snapshot");
    store.create_conversation(&conv).expect("create conv");
    let msg = Message::user(conv.id, None, "serialized from :memory:");
    store.insert_message(&msg).expect("insert msg");

    let report = store
        .backup_to_path(&nested_backup)
        .expect("backup in-memory store");
    assert_eq!(report.destination, nested_backup);
    assert!(report.bytes > 0);

    let reopened = Store::open(&nested_backup, Arc::new(MemorySecretStore::new()))
        .expect("reopen backed-up in-memory db");
    assert_eq!(
        reopened.get_message(msg.id).expect("read msg").content,
        "serialized from :memory:"
    );
}

#[cfg(unix)]
#[test]
fn backup_enforces_0600_permissions_and_rejects_symlinks_and_self_overwrite() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("live.db");
    let store = Store::open(&db_path, Arc::new(MemorySecretStore::new())).expect("open store");

    // 1. Fresh backup has 0o600 permissions and leaves no staging directories behind.
    let backup_path = dir.path().join("private_backup.db");
    store
        .backup_to_path(&backup_path)
        .expect("create private backup");
    let mode = fs::symlink_metadata(&backup_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "backup file must have owner-only 0o600 mode");

    let leftover_staging: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".shale-backup-")
        })
        .collect();
    assert!(
        leftover_staging.is_empty(),
        "staging directories must be cleaned up after backup"
    );

    // 2. Overwriting an existing permissive regular file replaces it with 0o600.
    fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o644)).unwrap();
    store
        .backup_to_path(&backup_path)
        .expect("overwrite regular backup");
    assert_eq!(
        fs::symlink_metadata(&backup_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 3. Existing symlink destination must be rejected without modifying target.
    let victim = dir.path().join("victim.txt");
    fs::write(&victim, b"do not clobber").unwrap();
    let link_dest = dir.path().join("link_backup.db");
    symlink(&victim, &link_dest).unwrap();
    let err = store.backup_to_path(&link_dest).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert_eq!(fs::read(&victim).unwrap(), b"do not clobber");

    // 4. Dangling symlink destination must be rejected without creating target.
    let never_created = dir.path().join("never_created.db");
    let dangling_dest = dir.path().join("dangling_backup.db");
    symlink(&never_created, &dangling_dest).unwrap();
    let err = store.backup_to_path(&dangling_dest).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
    assert!(!never_created.exists());

    // 5. Existing directory destination must be rejected.
    let subdir = dir.path().join("not_a_file");
    fs::create_dir(&subdir).unwrap();
    let err = store.backup_to_path(&subdir).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));

    // 6. Backing up onto the live database path itself must be rejected.
    let err = store.backup_to_path(&db_path).unwrap_err();
    assert!(matches!(err, StoreError::Io(_)));
}

#[test]
fn verify_backup_file_rejects_corrupt_non_shale_future_schema_and_symlinks() {
    let dir = tempdir().expect("create tempdir");

    // 1. Missing file.
    assert!(matches!(
        verify_backup_file(&dir.path().join("missing.db")),
        Err(StoreError::Io(_))
    ));

    // 2. Empty / truncated file.
    let tiny = dir.path().join("tiny.db");
    fs::write(&tiny, b"SQLite").unwrap();
    assert!(matches!(
        verify_backup_file(&tiny),
        Err(StoreError::Corrupt { .. })
    ));

    // 3. Plaintext non-SQLite file.
    let garbage = dir.path().join("garbage.db");
    fs::write(&garbage, b"this is definitely not a sqlite database file").unwrap();
    assert!(matches!(
        verify_backup_file(&garbage),
        Err(StoreError::Corrupt { .. })
    ));

    // 4. Valid SQLite file that is NOT a Shale database (no schema_migrations).
    let foreign_db = dir.path().join("foreign.db");
    {
        let conn = Connection::open(&foreign_db).unwrap();
        conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
            .unwrap();
    }
    assert!(matches!(
        verify_backup_file(&foreign_db),
        Err(StoreError::Corrupt {
            context: "backup_schema",
            ..
        })
    ));

    // 5. Shale database claiming a schema version newer than supported.
    let future_db = dir.path().join("future.db");
    {
        let store = Store::open(&future_db, Arc::new(MemorySecretStore::new())).unwrap();
        drop(store);
        let conn = Connection::open(&future_db).unwrap();
        conn.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (9999, 'future', 0)",
            [],
        )
        .unwrap();
    }
    assert!(matches!(
        verify_backup_file(&future_db),
        Err(StoreError::SchemaTooNew { found: 9999, .. })
    ));

    // 6. Structurally corrupted backup (corrupted payload pages failing quick_check).
    let live_db = dir.path().join("source.db");
    let corrupt_backup = dir.path().join("corrupt_pages.db");
    {
        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        let conv = Conversation::new("Payload");
        store.create_conversation(&conv).unwrap();
        let blob = "z".repeat(2048);
        for i in 0..30 {
            store
                .insert_message(&Message::user(conv.id, None, format!("msg {i} {blob}")))
                .unwrap();
        }
        store.backup_to_path(&corrupt_backup).unwrap();
    }
    let mut raw = fs::read(&corrupt_backup).unwrap();
    let len = raw.len();
    assert!(len >= 32 * 1024);
    for byte in &mut raw[len - 4096..len] {
        *byte = 0xFF;
    }
    fs::write(&corrupt_backup, &raw).unwrap();
    assert!(verify_backup_file(&corrupt_backup).is_err());

    // 7. Symlink pointing to a valid backup must be rejected on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let good_backup = dir.path().join("good.db");
        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        store.backup_to_path(&good_backup).unwrap();
        let link = dir.path().join("link_to_good.db");
        symlink(&good_backup, &link).unwrap();
        assert!(matches!(verify_backup_file(&link), Err(StoreError::Io(_))));
    }
}

#[test]
fn restore_rejects_corrupt_backup_without_modifying_existing_database() {
    let dir = tempdir().expect("create tempdir");
    let live_db = dir.path().join("live.db");
    let corrupt_backup = dir.path().join("corrupt.db");

    let conv = Conversation::new("Must Survive Failed Restore");
    let msg = Message::user(conv.id, None, "precious user conversation");
    {
        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&conv).unwrap();
        store.insert_message(&msg).unwrap();
    }

    fs::write(&corrupt_backup, b"not a valid sqlite backup at all").unwrap();
    let err = restore_database_from_backup(&corrupt_backup, &live_db).unwrap_err();
    assert!(matches!(err, StoreError::Corrupt { .. }));

    // Existing DB must remain completely intact with no pre-restore quarantine created.
    let pre_restore_files: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(".pre-restore.")
        })
        .collect();
    assert!(pre_restore_files.is_empty());

    let reopened = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        reopened.get_message(msg.id).unwrap().content,
        "precious user conversation"
    );
}

#[test]
fn restore_roundtrip_quarantines_existing_db_cleans_stale_sidecars_and_restores_data() {
    let dir = tempdir().expect("create tempdir");
    let live_db = dir.path().join("profile").join("shale.db");
    let backup_path = dir.path().join("snapshots").join("good_backup.db");

    // 1. Seed initial state and create verified quiescent backup.
    let original_conv = Conversation::new("Before Upgrade");
    let original_msg = Message::user(
        original_conv.id,
        None,
        "restore_roundtrip_needle original transcript",
    );
    {
        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&original_conv).unwrap();
        store.insert_message(&original_msg).unwrap();
        store.set_setting("profile_state", "v1_clean").unwrap();
        store.backup_to_path(&backup_path).unwrap();
    }

    // 2. Diverge live_db after the backup and plant stale -wal/-shm sidecars.
    let post_backup_conv = Conversation::new("After Backup Divergence");
    let post_backup_msg = Message::user(post_backup_conv.id, None, "diverged content");
    {
        let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&post_backup_conv).unwrap();
        store.insert_message(&post_backup_msg).unwrap();
        store.set_setting("profile_state", "v2_diverged").unwrap();
    }
    let stale_wal = sidecar_path(&live_db, "-wal");
    let stale_shm = sidecar_path(&live_db, "-shm");
    fs::write(&stale_wal, b"stale wal bytes that must never replay").unwrap();
    fs::write(&stale_shm, b"stale shm bytes").unwrap();

    // 3. Execute verified restore.
    let report = restore_database_from_backup(&backup_path, &live_db)
        .expect("restore from verified backup must succeed");

    assert_eq!(report.source_backup, backup_path);
    assert_eq!(report.target_db, live_db);
    assert!(report.bytes > 0);
    let prev_backup = report
        .previous_db_backup
        .expect("existing DB must be quarantined before replacement");
    assert!(
        prev_backup.exists(),
        "pre-restore safety backup must exist at {}",
        prev_backup.display()
    );

    // Stale -wal/-shm sidecars must be moved/cleaned off the restored live_db path.
    assert!(!stale_wal.exists(), "stale -wal sidecar must be cleaned");
    assert!(!stale_shm.exists(), "stale -shm sidecar must be cleaned");
    assert!(
        sidecar_path(&prev_backup, "-wal").exists(),
        "previous DB's -wal sidecar should be preserved beside the pre-restore backup"
    );

    // Original backup file must remain intact and valid.
    verify_backup_file(&backup_path).expect("source backup must remain intact");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::symlink_metadata(&live_db).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "restored DB must have 0o600 mode on Unix");
    }

    // 4. Reopen live_db and confirm exact round-trip state + working FTS5 search.
    let restored = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
    assert!(restored.conversation_exists(original_conv.id).unwrap());
    assert!(!restored.conversation_exists(post_backup_conv.id).unwrap());
    assert_eq!(
        restored.get_message(original_msg.id).unwrap().content,
        "restore_roundtrip_needle original transcript"
    );
    assert_eq!(
        restored.get_setting("profile_state").unwrap(),
        Some("v1_clean".to_owned())
    );
    let (hits, _) = restored
        .search_messages("restore_roundtrip_needle", 10)
        .expect("FTS5 search on restored DB");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, original_conv.id);

    // 5. Reject symlink restore targets and symlink sidecars on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let victim = dir.path().join("restore_victim.db");
        fs::write(&victim, b"untouched").unwrap();
        let link_target = dir.path().join("link_target.db");
        symlink(&victim, &link_target).unwrap();
        assert!(matches!(
            restore_database_from_backup(&backup_path, &link_target),
            Err(StoreError::Io(_))
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");

        let real_target = dir.path().join("sidecar_link_target.db");
        let wal_link = sidecar_path(&real_target, "-wal");
        symlink(&victim, &wal_link).unwrap();
        assert!(matches!(
            restore_database_from_backup(&backup_path, &real_target),
            Err(StoreError::Io(_))
        ));
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    }
}
