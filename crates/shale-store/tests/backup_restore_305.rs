//! Integration tests for Issue #305:
//! - Quiescent SQLite backup via `VACUUM INTO` (`Store::backup_to_path`),
//!   including active WAL traffic and uncheckpointed WAL frames
//! - Backup integrity verification (`verify_backup_file` + `PRAGMA quick_check(1)`)
//! - Verified atomic restore (`restore_database_from_backup`), the kept previous
//!   database, stale `-wal`/`-shm` cleanup, and symlink/corruption guards
//!
//! Stops and failures in the middle of a restore are tested in `src/backup.rs`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use rusqlite::{Connection, OpenFlags};
use shale_core::{Conversation, McpServerConfig, Message, SecretKey, SecretStore};
use shale_store::{
    ExistingFile, MemorySecretStore, Store, StoreError, backup_database_file, checkpoint_store_wal,
    restore_database_from_backup, verify_backup_file,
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

    // 2. An existing file is kept unless the caller asks to replace it.
    let closed_db = dir.path().join("closed.db");
    drop(Store::open(&closed_db, Arc::new(MemorySecretStore::new())).unwrap());
    fs::write(&backup_path, "older backup").unwrap();
    fs::set_permissions(&backup_path, fs::Permissions::from_mode(0o644)).unwrap();
    for result in [
        store.backup_to_path(&backup_path),
        backup_database_file(&closed_db, &backup_path, ExistingFile::Keep),
    ] {
        let Err(StoreError::Io(err)) = result else {
            panic!("an existing file must be refused: {result:?}");
        };
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&backup_path).unwrap(), b"older backup");
    }
    backup_database_file(&closed_db, &backup_path, ExistingFile::Replace)
        .expect("replace when asked to");
    verify_backup_file(&backup_path).unwrap();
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
        // The `-wal` is overwritten below, so nothing may be only there.
        checkpoint_store_wal(&store).unwrap();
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
    verify_backup_file(&prev_backup).expect("the previous database is kept as one file");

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

#[test]
fn restore_from_pre_restore_safety_backup_preserves_wal_only_messages() {
    let dir = tempdir().expect("create tempdir");
    let seed_db = dir.path().join("seed.db");
    let older_backup = dir.path().join("older_backup.db");
    let target_db = dir.path().join("live.db");

    // 1. Seed a database, checkpoint the schema + baseline message, and create an older backup.
    let conv = Conversation::new("Safety Backup WAL Thread");
    let baseline_msg = Message::user(conv.id, None, "checkpointed_baseline_message");
    let mut wal_only_messages = Vec::new();
    {
        let store = Store::open(&seed_db, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&conv).unwrap();
        store.insert_message(&baseline_msg).unwrap();
        checkpoint_store_wal(&store).unwrap();
        store.backup_to_path(&older_backup).unwrap();

        // 2. Pin WAL checkpointing so subsequent newer messages exist ONLY in `-wal`.
        let pinner = Connection::open_with_flags(
            &seed_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        pinner
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM conversations;")
            .unwrap();

        for i in 0..8 {
            let msg = Message::user(conv.id, None, format!("newest_wal_only_message_{i}"));
            wal_only_messages.push(msg.id);
            store.insert_message(&msg).unwrap();
        }
        store
            .set_setting("wal_only_setting", "committed_in_wal_only")
            .unwrap();

        // Snapshot the uncheckpointed main file + -wal + -shm to `target_db` (simulating a
        // database with checkpointed schema and newer WAL-only committed frames).
        let seed_wal = sidecar_path(&seed_db, "-wal");
        let seed_shm = sidecar_path(&seed_db, "-shm");
        assert!(fs::metadata(&seed_wal).unwrap().len() > 0);
        fs::copy(&seed_db, &target_db).unwrap();
        fs::copy(&seed_wal, sidecar_path(&target_db, "-wal")).unwrap();
        if seed_shm.exists() {
            fs::copy(&seed_shm, sidecar_path(&target_db, "-shm")).unwrap();
        }

        // Confirm that copying ONLY the main file without `-wal` would indeed lose the newest
        // WAL-only rows while still passing SQLite structural verification.
        let main_only_copy = dir.path().join("main_only_without_wal.db");
        fs::copy(&target_db, &main_only_copy).unwrap();
        verify_backup_file(&main_only_copy).expect("main-only copy is structurally valid");
        let main_only_store =
            Store::open(&main_only_copy, Arc::new(MemorySecretStore::new())).unwrap();
        assert!(
            main_only_store.get_message(wal_only_messages[0]).is_err(),
            "test setup must ensure newest messages live exclusively in -wal"
        );
        drop(main_only_store);

        pinner.execute_batch("COMMIT;").unwrap();
    }

    let wal_db_main = fs::read(&target_db).unwrap();
    let wal_db_wal = fs::read(sidecar_path(&target_db, "-wal")).unwrap();

    // `verify_backup_file` must reject non-standalone databases that still depend on `-wal`.
    assert!(
        matches!(verify_backup_file(&target_db), Err(StoreError::Io(_))),
        "verify_backup_file must reject non-standalone inputs with WAL sidecars"
    );

    // 3. Restore the older backup over `target_db`. The `.pre-restore.*` safety backup must
    //    have the newest messages from the `-wal` in its one file.
    let first_restore =
        restore_database_from_backup(&older_backup, &target_db).expect("first restore");
    let safety_backup = first_restore
        .previous_db_backup
        .expect("previous DB must be quarantined to .pre-restore.*");
    verify_backup_file(&safety_backup).expect("the safety backup is one complete file");

    // Confirm `target_db` currently has the older state without the WAL-only messages.
    {
        let older_reopened = Store::open(&target_db, Arc::new(MemorySecretStore::new())).unwrap();
        assert!(older_reopened.get_message(baseline_msg.id).is_ok());
        assert!(older_reopened.get_message(wal_only_messages[0]).is_err());
    }

    // 4. Restore the `.pre-restore.*` safety backup ITSELF back into `target_db` and confirm
    //    every newest WAL-only message survived intact.
    let safety_main_before = fs::read(&safety_backup).unwrap();

    restore_database_from_backup(&safety_backup, &target_db)
        .expect("restoring the .pre-restore.* safety backup must succeed");

    // The safety backup itself is only read.
    assert_eq!(fs::read(&safety_backup).unwrap(), safety_main_before);

    let recovered = Store::open(&target_db, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        recovered.get_message(baseline_msg.id).unwrap().content,
        "checkpointed_baseline_message"
    );
    assert_eq!(
        recovered
            .get_setting("wal_only_setting")
            .unwrap()
            .as_deref(),
        Some("committed_in_wal_only")
    );
    for (i, id) in wal_only_messages.iter().enumerate() {
        assert_eq!(
            recovered.get_message(*id).unwrap().content,
            format!("newest_wal_only_message_{i}"),
            "WAL-only message {i} must not be dropped when restoring safety backup"
        );
    }
    let (hits, _) = recovered
        .search_messages("newest_wal_only_message_7", 10)
        .expect("FTS5 search on restored WAL messages");
    assert_eq!(hits.len(), 1);
    drop(recovered);

    // 5. Also confirm restoring a copied database that has ONLY main + `-wal` (without `-shm`,
    //    and with read-only permissions on Unix) preserves every newest WAL-only message.
    let no_shm_backup = dir.path().join("no_shm_safety.db");
    fs::write(&no_shm_backup, &wal_db_main).unwrap();
    fs::write(sidecar_path(&no_shm_backup, "-wal"), &wal_db_wal).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&no_shm_backup, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(
            sidecar_path(&no_shm_backup, "-wal"),
            fs::Permissions::from_mode(0o444),
        )
        .unwrap();
    }

    let restored_no_shm = dir.path().join("restored_from_no_shm.db");
    restore_database_from_backup(&no_shm_backup, &restored_no_shm)
        .expect("restore from read-only main + -wal without -shm must succeed");
    let reopened_no_shm =
        Store::open(&restored_no_shm, Arc::new(MemorySecretStore::new())).unwrap();
    for (i, id) in wal_only_messages.iter().enumerate() {
        assert_eq!(
            reopened_no_shm.get_message(*id).unwrap().content,
            format!("newest_wal_only_message_{i}")
        );
    }
}

#[test]
fn backup_and_restore_reject_live_sidecar_paths_and_unrelated_existing_sidecars() {
    let dir = tempdir().expect("create tempdir");
    let live_db = dir.path().join("shale.db");
    let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();

    // Pin a reader so `-wal` and `-shm` exist with committed data.
    let pinner = Connection::open_with_flags(
        &live_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    pinner
        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM conversations;")
        .unwrap();
    let conv = Conversation::new("Live Sidecar Guard");
    let msg = Message::user(conv.id, None, "must_survive_sidecar_dest_rejection");
    store.create_conversation(&conv).unwrap();
    store.insert_message(&msg).unwrap();

    let live_wal = sidecar_path(&live_db, "-wal");
    let live_shm = sidecar_path(&live_db, "-shm");
    let live_journal = sidecar_path(&live_db, "-journal");
    assert!(live_wal.exists());
    let wal_before = fs::read(&live_wal).unwrap();

    // 1. Live Store::backup_to_path must reject all live SQLite sidecar paths
    //    (both existing `-wal`/`-shm` and non-existent `-journal`, plus dot-relative forms).
    for forbidden in [&live_db, &live_wal, &live_shm, &live_journal] {
        let err = store.backup_to_path(forbidden).unwrap_err();
        assert!(
            matches!(err, StoreError::Io(_)),
            "expected Io InvalidInput for {}, got {err:?}",
            forbidden.display()
        );
    }
    let dotted_wal = dir.path().join(".").join("shale.db-wal");
    assert!(matches!(
        store.backup_to_path(&dotted_wal),
        Err(StoreError::Io(_))
    ));
    assert_eq!(
        fs::read(&live_wal).unwrap(),
        wal_before,
        "rejected backup to live -wal must not modify live WAL"
    );

    // 2. Read-only backup_database_file must likewise reject live sidecar paths.
    for forbidden in [&live_db, &live_wal, &live_shm, &live_journal] {
        assert!(
            matches!(
                backup_database_file(&live_db, forbidden, ExistingFile::Keep),
                Err(StoreError::Io(_))
            ),
            "backup_database_file must reject {}",
            forbidden.display()
        );
    }

    // 3. Reject destinations that already have unrelated existing sidecars (-wal/-shm/-journal).
    for suffix in ["-wal", "-shm", "-journal"] {
        let other_dest = dir
            .path()
            .join(format!("other_{}.db", suffix.trim_start_matches('-')));
        fs::write(&other_dest, b"existing unrelated db").unwrap();
        let unrelated_sidecar = sidecar_path(&other_dest, suffix);
        fs::write(&unrelated_sidecar, b"unrelated sidecar bytes").unwrap();

        assert!(
            matches!(store.backup_to_path(&other_dest), Err(StoreError::Io(_))),
            "Store::backup_to_path must reject destination with existing {suffix}"
        );
        assert!(
            matches!(
                backup_database_file(&live_db, &other_dest, ExistingFile::Keep),
                Err(StoreError::Io(_))
            ),
            "backup_database_file must reject destination with existing {suffix}"
        );
        assert_eq!(fs::read(&other_dest).unwrap(), b"existing unrelated db");
        assert_eq!(
            fs::read(&unrelated_sidecar).unwrap(),
            b"unrelated sidecar bytes"
        );
    }

    // Confirm live DB still has its committed WAL-only message intact.
    assert_eq!(
        store.get_message(msg.id).unwrap().content,
        "must_survive_sidecar_dest_rejection"
    );
    pinner.execute_batch("COMMIT;").unwrap();
    drop(pinner);
    drop(store);

    // 4. Restore must reject source/target collisions across main files and sidecars.
    let valid_backup = dir.path().join("valid.db");
    backup_database_file(&live_db, &valid_backup, ExistingFile::Keep).unwrap();

    for suffix in ["-wal", "-shm", "-journal"] {
        // Target is a sidecar of backup_path (e.g. restore valid.db -> valid.db-wal).
        let backup_sidecar = sidecar_path(&valid_backup, suffix);
        assert!(
            matches!(
                restore_database_from_backup(&valid_backup, &backup_sidecar),
                Err(StoreError::Io(_))
            ),
            "restore must reject target matching backup {suffix}"
        );

        // Source is a sidecar of target_db (e.g. restore target.db-wal -> target.db).
        let target = dir
            .path()
            .join(format!("target_{}.db", suffix.trim_start_matches('-')));
        let target_sidecar = sidecar_path(&target, suffix);
        fs::copy(&valid_backup, &target_sidecar).unwrap();
        assert!(
            matches!(
                restore_database_from_backup(&target_sidecar, &target),
                Err(StoreError::Io(_))
            ),
            "restore must reject source matching target {suffix}"
        );
    }
}

#[test]
fn backup_database_file_opens_readonly_and_rejects_empty_or_unrelated_sqlite_unchanged() {
    let dir = tempdir().expect("create tempdir");

    // 1. Existing 0-byte empty file must be rejected without modifying it.
    let empty_file = dir.path().join("empty.db");
    fs::write(&empty_file, b"").unwrap();
    let dest_empty = dir.path().join("out_empty.db");
    let err = backup_database_file(&empty_file, &dest_empty, ExistingFile::Keep).unwrap_err();
    assert!(matches!(
        err,
        StoreError::Corrupt {
            context: "backup_header",
            ..
        }
    ));
    assert_eq!(fs::read(&empty_file).unwrap(), b"");
    assert!(!dest_empty.exists());

    // 2. Non-SQLite text file must be rejected without modifying it.
    let plaintext = dir.path().join("notes.txt");
    fs::write(&plaintext, b"not a sqlite file at all").unwrap();
    let dest_plain = dir.path().join("out_plain.db");
    assert!(matches!(
        backup_database_file(&plaintext, &dest_plain, ExistingFile::Keep),
        Err(StoreError::Corrupt {
            context: "backup_header",
            ..
        })
    ));
    assert_eq!(fs::read(&plaintext).unwrap(), b"not a sqlite file at all");
    assert!(!dest_plain.exists());

    // 3. Unrelated valid SQLite file must be rejected without adding Shale tables or altering bytes.
    let unrelated = dir.path().join("unrelated.db");
    {
        let conn = Connection::open(&unrelated).unwrap();
        conn.execute_batch(
            "CREATE TABLE app_notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
             INSERT INTO app_notes (body) VALUES ('hello from another app');",
        )
        .unwrap();
    }
    let unrelated_before = fs::read(&unrelated).unwrap();
    let dest_unrelated = dir
        .path()
        .join("nested_not_created")
        .join("out_unrelated.db");
    assert!(matches!(
        backup_database_file(&unrelated, &dest_unrelated, ExistingFile::Keep),
        Err(StoreError::Corrupt {
            context: "backup_schema",
            ..
        })
    ));
    assert_eq!(
        fs::read(&unrelated).unwrap(),
        unrelated_before,
        "unrelated SQLite file must remain byte-for-byte unchanged"
    );
    assert!(!dest_unrelated.exists());
    assert!(
        !dir.path().join("nested_not_created").exists(),
        "failed validation must not create destination parent directories"
    );

    // 4. Valid Shale DB with active uncheckpointed WAL frames backs up read-only with all rows.
    let live_db = dir.path().join("live_shale.db");
    let store = Store::open(&live_db, Arc::new(MemorySecretStore::new())).unwrap();
    let pinner = Connection::open_with_flags(
        &live_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    pinner
        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM conversations;")
        .unwrap();
    let conv = Conversation::new("Read-Only Backup WAL Thread");
    let msg = Message::user(conv.id, None, "readonly_wal_frame_payload");
    store.create_conversation(&conv).unwrap();
    store.insert_message(&msg).unwrap();

    let backup_dest = dir.path().join("readonly_backup.db");
    let report =
        backup_database_file(&live_db, &backup_dest, ExistingFile::Keep).expect("read-only backup");
    assert_eq!(report.destination, backup_dest);
    verify_backup_file(&backup_dest).expect("backup must be standalone and valid");
    let reopened = Store::open(&backup_dest, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        reopened.get_message(msg.id).unwrap().content,
        "readonly_wal_frame_payload"
    );

    pinner.execute_batch("COMMIT;").unwrap();
}

#[cfg(unix)]
#[test]
fn restore_and_backup_preserve_existing_parent_dir_permissions_and_use_private_staging() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempdir().expect("create tempdir");
    let shared_dir = dir.path().join("shared_workdir");
    fs::create_dir(&shared_dir).unwrap();
    fs::set_permissions(&shared_dir, fs::Permissions::from_mode(0o755)).unwrap();

    let source_db = dir.path().join("source.db");
    let backup_file = dir.path().join("good_backup.db");
    {
        let store = Store::open(&source_db, Arc::new(MemorySecretStore::new())).unwrap();
        let conv = Conversation::new("Permission Preservation");
        store.create_conversation(&conv).unwrap();
        store.backup_to_path(&backup_file).unwrap();
    }

    // 1. Failing restore into an existing 0o755 directory (e.g. symlink target) must NOT chmod it.
    let victim = dir.path().join("victim.db");
    fs::write(&victim, b"untouched").unwrap();
    let symlink_target = shared_dir.join("test.db");
    symlink(&victim, &symlink_target).unwrap();
    assert!(restore_database_from_backup(&backup_file, &symlink_target).is_err());
    assert_eq!(
        fs::symlink_metadata(&shared_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "failed restore must not chmod existing parent directory"
    );
    fs::remove_file(&symlink_target).unwrap();

    // 2. Failing restore with a corrupt backup must NOT chmod the existing parent directory.
    let corrupt_backup = dir.path().join("corrupt.db");
    fs::write(&corrupt_backup, b"not sqlite").unwrap();
    let real_target = shared_dir.join("test.db");
    assert!(restore_database_from_backup(&corrupt_backup, &real_target).is_err());
    assert_eq!(
        fs::symlink_metadata(&shared_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "corrupt backup rejection must not chmod existing parent directory"
    );

    // 3. Successful restore into an existing 0o755 directory preserves 0o755 on parent while
    //    setting 0o600 on the restored DB file and cleaning up the private staging directory.
    restore_database_from_backup(&backup_file, &real_target).expect("restore into shared_dir");
    assert_eq!(
        fs::symlink_metadata(&shared_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "successful restore must preserve existing parent directory permissions"
    );
    assert_eq!(
        fs::symlink_metadata(&real_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "restored DB file must have 0o600 permissions"
    );
    let staging_leftovers: Vec<_> = fs::read_dir(&shared_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".restore-"))
        .collect();
    assert!(staging_leftovers.is_empty());

    // 4. Backup into an existing 0o755 directory also preserves 0o755 on parent.
    let backup_in_shared = shared_dir.join("exported_backup.db");
    backup_database_file(&source_db, &backup_in_shared, ExistingFile::Keep)
        .expect("backup into shared_dir");
    assert_eq!(
        fs::symlink_metadata(&shared_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        fs::symlink_metadata(&backup_in_shared)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // 5. Restoring into a brand-new missing directory creates that new directory with 0o700.
    let new_dir = dir.path().join("newly_created_private_dir");
    let new_target = new_dir.join("shale.db");
    restore_database_from_backup(&backup_file, &new_target).expect("restore into new dir");
    assert_eq!(
        fs::symlink_metadata(&new_dir).unwrap().permissions().mode() & 0o777,
        0o700,
        "newly created parent directory should default to 0o700 on Unix"
    );
}

/// A plain copy of `shale.db` on a read-only volume, such as a Time Machine backup. SQLite
/// cannot open it there, because a database in WAL mode needs files next to it.
#[cfg(unix)]
#[test]
fn restores_and_backs_up_a_plain_copy_in_a_read_only_folder() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().expect("create tempdir");
    let read_only = dir.path().join("volume");
    let copy = read_only.join("shale.db");
    let chat = Conversation::new("On a read-only volume");
    {
        let store = Store::open(&copy, Arc::new(MemorySecretStore::new())).unwrap();
        store.create_conversation(&chat).unwrap();
        checkpoint_store_wal(&store).unwrap();
    }
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(sidecar_path(&copy, suffix));
    }
    fs::set_permissions(&copy, fs::Permissions::from_mode(0o400)).unwrap();
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o500)).unwrap();

    let restored = dir.path().join("restored.db");
    let backup = dir.path().join("backup.db");
    let results = (
        restore_database_from_backup(&copy, &restored),
        backup_database_file(&copy, &backup, ExistingFile::Keep),
    );
    let files_in_volume = fs::read_dir(&read_only).unwrap().count();
    fs::set_permissions(&read_only, fs::Permissions::from_mode(0o700)).unwrap();

    results.0.expect("restore from a read-only folder");
    results.1.expect("back up from a read-only folder");
    assert_eq!(files_in_volume, 1);
    for path in [restored, backup] {
        let store = Store::open(&path, Arc::new(MemorySecretStore::new())).unwrap();
        assert!(store.conversation_exists(chat.id).unwrap());
    }
}

#[test]
fn backup_holds_no_key() {
    let dir = tempdir().expect("create tempdir");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(dir.path().join("shale.db"), Arc::clone(&secrets)).unwrap();
    let canaries = [
        "sk-canary-provider-key",
        "canary-mcp-env",
        "canary-mcp-header",
        "canary-mcp-query",
    ];
    secrets.set("openai", &SecretKey::new(canaries[0])).unwrap();
    for (id, transport) in [
        (
            "local",
            serde_json::json!({
                "type": "stdio", "command": "server", "args": [], "env": {"TOKEN": canaries[1]},
            }),
        ),
        (
            "remote",
            serde_json::json!({
                "type": "http",
                "url": format!("https://mcp.example.com/mcp?token={}", canaries[3]),
                "headers": {"Authorization": canaries[2]},
            }),
        ),
    ] {
        let server: McpServerConfig = serde_json::from_value(serde_json::json!({
            "id": id, "name": id, "enabled": true, "transport": transport,
        }))
        .unwrap();
        store.upsert_mcp_server(&server).unwrap();
    }

    let backup = dir.path().join("backup.db");
    store.backup_to_path(&backup).unwrap();
    let bytes = fs::read(&backup).unwrap();
    let contains = |text: &str| {
        bytes
            .windows(text.len())
            .any(|part| part == text.as_bytes())
    };
    assert!(contains("mcp.example.com"), "the servers are in the backup");
    for canary in canaries {
        assert!(!contains(canary), "{canary} is in the backup");
    }
}
