//! Regression tests for Issue #111:
//! - Genuine SQLite corruption classification (`SQLITE_CORRUPT` / `SQLITE_NOTADB` only)
//! - Non-destructive index / FTS5 rebuild (`repair_store_indexes`)
//! - Throttled background `PRAGMA quick_check(1)` (`run_throttled_integrity_check`)

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::sync::Arc;

use shale_core::{Conversation, Message, SecretStore};
use shale_store::secrets::{
    DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS, IntegrityCheckCancel, IntegrityCheckOutcome,
    LAST_INTEGRITY_CHECK_SETTING_KEY, checkpoint_store_wal, is_corrupt_store_error,
    is_interrupted_store_error, quick_check_readonly_path, quick_check_store, repair_store_indexes,
    run_throttled_integrity_check, run_throttled_integrity_check_weak,
};
use shale_store::{MemorySecretStore, Store, StoreError};
use tempfile::tempdir;

fn sqlite_err(code: i32) -> StoreError {
    StoreError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(code),
        None,
    ))
}

#[test]
fn is_corrupt_store_error_only_matches_sqlite_corrupt_and_notadb() {
    assert!(is_corrupt_store_error(&sqlite_err(
        rusqlite::ffi::SQLITE_CORRUPT
    )));
    assert!(is_corrupt_store_error(&sqlite_err(
        rusqlite::ffi::SQLITE_NOTADB
    )));

    // Domain decoding errors, quick_check complaints, busy/locked, schema-too-new,
    // and I/O errors must NOT be classified as quarantine-worthy SQLite corruption.
    assert!(!is_corrupt_store_error(&StoreError::Corrupt {
        context: "sqlite_quick_check",
        reason: "row 1 missing from index".to_owned(),
    }));
    assert!(!is_corrupt_store_error(&sqlite_err(
        rusqlite::ffi::SQLITE_BUSY
    )));
    assert!(!is_corrupt_store_error(&sqlite_err(
        rusqlite::ffi::SQLITE_LOCKED
    )));
    assert!(!is_corrupt_store_error(&StoreError::SchemaTooNew {
        found: 99,
        supported: 4,
    }));
    assert!(!is_corrupt_store_error(&StoreError::Io(
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied")
    )));
}

#[test]
fn run_throttled_integrity_check_skips_in_memory_store() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open_in_memory(secrets).expect("open in-memory store");
    let outcome =
        run_throttled_integrity_check(&store, 1_700_000_000, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS)
            .expect("in-memory integrity check");
    assert_eq!(outcome, IntegrityCheckOutcome::Skipped);
}

#[test]
fn run_throttled_integrity_check_throttles_weekly_and_runs_when_due() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("throttled.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets).expect("open file store");

    let t0 = 1_700_000_000_i64;
    let first = run_throttled_integrity_check(&store, t0, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS)
        .expect("first integrity check");
    assert_eq!(first, IntegrityCheckOutcome::Healthy);
    assert_eq!(
        store
            .get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)
            .expect("read last check setting"),
        Some(t0.to_string())
    );

    // Within the weekly window -> skipped without scanning.
    let within_hour =
        run_throttled_integrity_check(&store, t0 + 3600, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS)
            .expect("within-hour check");
    assert_eq!(within_hour, IntegrityCheckOutcome::Skipped);

    let just_before_due = run_throttled_integrity_check(
        &store,
        t0 + DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS - 1,
        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
    )
    .expect("just-before-due check");
    assert_eq!(just_before_due, IntegrityCheckOutcome::Skipped);

    // Once the weekly interval has elapsed -> runs again and updates timestamp.
    let t1 = t0 + DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS;
    let when_due = run_throttled_integrity_check(&store, t1, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS)
        .expect("due integrity check");
    assert_eq!(when_due, IntegrityCheckOutcome::Healthy);
    assert_eq!(
        store
            .get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)
            .expect("read updated last check setting"),
        Some(t1.to_string())
    );
}

#[test]
fn repair_store_indexes_rebuilds_btree_and_fts5_without_data_loss() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("repair.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(&db_path, secrets).expect("open file store");

    let conv = Conversation::new("Repairable Conversation");
    store.create_conversation(&conv).expect("create conv");
    let msg = Message::user(conv.id, None, "quantum cryptography notes for repair test");
    store.insert_message(&msg).expect("insert message");

    repair_store_indexes(&store).expect("repair indexes");
    quick_check_store(&store).expect("quick_check after repair");

    let (hits, _total) = store
        .search_messages("cryptography", 10)
        .expect("search after fts rebuild");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].conversation_id, conv.id);
}

#[test]
fn background_integrity_check_reports_needs_user_attention_without_moving_db() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("corrupt_tail.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    {
        let store = Store::open(&db_path, Arc::clone(&secrets)).expect("create store");
        let conv = Conversation::new("Large History");
        store.create_conversation(&conv).expect("create conv");
        let payload = "x".repeat(2048);
        for i in 0..40 {
            let msg = Message::user(conv.id, None, format!("entry {i} {payload}"));
            store.insert_message(&msg).expect("insert msg");
        }
        checkpoint_store_wal(&store).expect("checkpoint wal");
    }

    // Corrupt only the final 4 KiB page (message/FTS payload) while leaving the
    // SQLite header, schema, and settings pages intact so Store::open succeeds.
    let mut raw = fs::read(&db_path).expect("read db");
    let len = raw.len();
    assert!(len >= 32 * 1024, "expected multi-page db, got {len} bytes");
    for byte in &mut raw[len - 4096..len] {
        *byte = 0xFF;
    }
    fs::write(&db_path, &raw).expect("write corrupted tail page");

    let store = Store::open(&db_path, secrets).expect("Store::open should succeed");
    let outcome =
        run_throttled_integrity_check(&store, 1_700_000_000, DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS)
            .expect("background integrity check should return NeedsUserAttention");

    assert!(
        matches!(outcome, IntegrityCheckOutcome::NeedsUserAttention { .. }),
        "expected NeedsUserAttention, got {outcome:?}"
    );
    assert!(
        db_path.exists(),
        "background integrity check must never delete or quarantine the database"
    );
}

#[test]
fn run_throttled_integrity_check_weak_respects_cancel_and_does_not_pin_store() {
    let dir = tempdir().expect("create tempdir");
    let db_path = dir.path().join("weak_cancel.db");
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open(&db_path, secrets).expect("open file store"));
    let weak = Arc::downgrade(&store);

    // Holding a Weak<Store> must not increase Arc::strong_count (critical for
    // ShutdownCoordinator's Arc::strong_count(&store) <= 1 drain check).
    assert_eq!(Arc::strong_count(&store), 1);

    // Pre-cancelled handle skips immediately without touching the DB or setting timestamp.
    let pre_cancel = IntegrityCheckCancel::new();
    pre_cancel.cancel();
    let cancelled_outcome = run_throttled_integrity_check_weak(
        &weak,
        1_700_000_000,
        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
        &pre_cancel,
    )
    .expect("cancelled weak check");
    assert_eq!(cancelled_outcome, IntegrityCheckOutcome::Skipped);
    assert_eq!(
        store
            .get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)
            .expect("read setting after cancel"),
        None
    );

    // Cancelled direct read-only check surfaces SQLITE_INTERRUPT (not corruption).
    let interrupted_err = quick_check_readonly_path(&db_path, Some(&pre_cancel))
        .expect_err("cancelled quick_check_readonly_path must return interrupted error");
    assert!(is_interrupted_store_error(&interrupted_err));
    assert!(!is_corrupt_store_error(&interrupted_err));

    // Uncancelled weak check succeeds, records timestamp, and leaves strong_count == 1.
    let live_cancel = IntegrityCheckCancel::new();
    let healthy = run_throttled_integrity_check_weak(
        &weak,
        1_700_000_000,
        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
        &live_cancel,
    )
    .expect("live weak check");
    assert_eq!(healthy, IntegrityCheckOutcome::Healthy);
    assert_eq!(Arc::strong_count(&store), 1);

    // Once the Store is dropped during shutdown, the weak check skips cleanly.
    drop(store);
    let dropped_outcome = run_throttled_integrity_check_weak(
        &weak,
        1_700_000_000 + DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
        DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
        &live_cancel,
    )
    .expect("dropped store weak check");
    assert_eq!(dropped_outcome, IntegrityCheckOutcome::Skipped);
}
