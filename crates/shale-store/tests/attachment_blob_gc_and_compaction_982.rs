//! Integration tests for issue #982:
//! - Non-destructive attachment-blob audit & orphan GC without full salvage
//! - Live-reference retention across branches, drafts, arena sessions, unreadable rows, and concurrent inserts
//! - Single-conversation, branch-subtree, and bulk-conversation delete GC
//! - Manual compaction for legacy non-auto_vacuum DBs (including above-threshold / free-space / cancellation)

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use rusqlite::{Connection, params};
use sha2::{Digest as _, Sha256};
use shale_core::{
    ArenaColumn, ArenaSession, Attachment, AttachmentId, AttachmentKind, Conversation, Message,
    ModelParams, ProviderKind, UnsentDraft, encode_base64,
};
use shale_store::migrations::MIGRATIONS;
use shale_store::{
    COMPACTION_SPACE_MARGIN, CompactionOutcome, IntegrityCheckCancel, MAX_COMPACTION_BYTES,
    MemorySecretStore, StorageMaintenance, Store, audit_attachment_blobs,
    audit_attachment_blobs_readonly_path, checkpoint_store_wal, compact_database_with_space_probe,
    gc_attachment_blobs, quick_check_store, required_compaction_space,
};
use tempfile::tempdir;

fn open_store(path: &Path) -> Arc<Store> {
    Arc::new(Store::open(path, Arc::new(MemorySecretStore::new())).unwrap())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn make_payload(len: usize, seed: u64, marker: &[u8]) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    if !marker.is_empty() && out.len() >= marker.len() {
        let start = out.len() / 2 - marker.len() / 2;
        out[start..start + marker.len()].copy_from_slice(marker);
    }
    out
}

fn image_attachment(name: &str, raw: &[u8]) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.to_owned(),
        mime_type: "image/png".to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: raw.len() as u64,
        path: None,
        data_base64: Some(encode_base64(raw)),
        blob_sha256: None,
    }
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn count_byte_occurrences(path: &Path, needle: &[u8]) -> usize {
    [path.to_path_buf(), wal_path(path)]
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .map(|haystack| {
            haystack
                .windows(needle.len())
                .filter(|window| *window == needle)
                .count()
        })
        .sum()
}

fn raw_attachments_json(path: &Path, message_id: shale_core::MessageId) -> String {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT attachments_json FROM messages WHERE id = ?1",
            params![message_id.to_string()],
            |r| r.get(0),
        )
        .unwrap()
}

fn link_count(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM message_attachment_blobs", [], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
fn audit_and_gc_detects_dangling_refs_rebuilds_missing_links_drops_stale_links_and_gcs_orphans() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("audit_gc.db");
    let store = open_store(&db_path);

    let conv = Conversation::new("Blob Audit");
    store.create_conversation(&conv).unwrap();

    let ok_raw = make_payload(4096, 1, b"OK-LIVE-982");
    let missing_link_raw = make_payload(8192, 2, b"MISSING-LINK-982");
    let swapped_raw = make_payload(6144, 3, b"SWAPPED-LIVE-982");
    let stale_only_raw = make_payload(5120, 4, b"STALE-ORPHAN-982");
    let unlinked_orphan_raw = make_payload(10240, 5, b"UNLINKED-ORPHAN-982");

    let ok_sha = sha256_hex(&ok_raw);
    let missing_link_sha = sha256_hex(&missing_link_raw);
    let swapped_sha = sha256_hex(&swapped_raw);
    let stale_only_sha = sha256_hex(&stale_only_raw);
    let unlinked_orphan_sha = sha256_hex(&unlinked_orphan_raw);

    let mut m_ok = Message::user(conv.id, None, "ok");
    m_ok.attachments.push(image_attachment("ok.png", &ok_raw));
    let mut m_missing = Message::user(conv.id, Some(m_ok.id), "missing link");
    m_missing
        .attachments
        .push(image_attachment("missing.png", &missing_link_raw));
    let mut m_swapped = Message::user(conv.id, Some(m_missing.id), "swapped");
    m_swapped
        .attachments
        .push(image_attachment("swapped.png", &swapped_raw));
    let mut m_stale = Message::user(conv.id, Some(m_swapped.id), "stale");
    m_stale
        .attachments
        .push(image_attachment("stale.png", &stale_only_raw));
    let m_dangling = Message::user(conv.id, Some(m_stale.id), "dangling");

    for msg in [&m_ok, &m_missing, &m_swapped, &m_stale, &m_dangling] {
        store.insert_message(msg).unwrap();
    }
    checkpoint_store_wal(&store).unwrap();

    // Introduce every kind of inconsistency via a raw SQLite connection with triggers disabled:
    // 1. Missing link row for m_missing -> missing_link_sha
    // 2. Swapped link: remove real link (m_swapped, swapped_sha) and add stale link (m_ok, swapped_sha)
    //    so GC MUST rebuild (m_swapped, swapped_sha) BEFORE deleting (m_ok, swapped_sha)!
    // 3. Stale-only blob: clear m_stale.attachments_json while leaving its link row in place
    // 4. Unlinked orphan blob: insert directly into attachment_blobs with 0 links
    // 5. Dangling blob_sha256 ref on m_dangling (pointing to absent digest)
    let dangling_json = serde_json::to_string(&vec![Attachment {
        id: AttachmentId::new(),
        name: "missing-blob.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 123,
        path: None,
        data_base64: None,
        blob_sha256: Some("e".repeat(64)),
    }])
    .unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        conn.execute(
            "DELETE FROM message_attachment_blobs WHERE message_id = ?1 AND sha256 = ?2",
            params![m_missing.id.to_string(), missing_link_sha],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM message_attachment_blobs WHERE message_id = ?1 AND sha256 = ?2",
            params![m_swapped.id.to_string(), swapped_sha],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message_attachment_blobs (message_id, sha256) VALUES (?1, ?2)",
            params![m_ok.id.to_string(), swapped_sha],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET attachments_json = '[]' WHERE id = ?1",
            params![m_stale.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
             VALUES (?1, 'image/png', ?2, ?3)",
            params![
                unlinked_orphan_sha,
                unlinked_orphan_raw.len() as i64,
                unlinked_orphan_raw
            ],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET attachments_json = ?2 WHERE id = ?1",
            params![m_dangling.id.to_string(), dangling_json],
        )
        .unwrap();
    }

    // Read-only audit via both Store and readonly path detects every issue without modifying DB.
    let audit = audit_attachment_blobs(&store).unwrap();
    let audit_ro = audit_attachment_blobs_readonly_path(&db_path).unwrap();
    assert_eq!(audit, audit_ro);
    assert!(!audit.is_consistent());
    assert!(audit.has_repairable_issues());
    assert_eq!(audit.total_blobs, 5);
    assert_eq!(audit.dangling_blob_refs, 1);
    assert_eq!(audit.messages_with_dangling_refs, 1);
    assert_eq!(audit.missing_links, 2); // m_missing + m_swapped
    assert_eq!(audit.stale_links, 2); // (m_ok, swapped_sha) + (m_stale, stale_only_sha)
    assert_eq!(audit.unreferenced_blobs, 2); // stale_only + unlinked_orphan
    assert_eq!(
        audit.unreferenced_blob_bytes,
        (stale_only_raw.len() + unlinked_orphan_raw.len()) as u64
    );
    assert_eq!(audit.unreadable_messages, 0);

    // Non-destructive GC repairs links and removes both orphan blobs without touching messages.
    let gc = gc_attachment_blobs(&store).unwrap();
    assert_eq!(gc.audit, audit);
    assert_eq!(gc.links_rebuilt, 2);
    assert_eq!(gc.stale_links_removed, 2);
    assert_eq!(gc.orphaned_blobs_deleted, 2);
    assert_eq!(
        gc.reclaimed_bytes,
        (stale_only_raw.len() + unlinked_orphan_raw.len()) as u64
    );

    // Every live blob (including swapped_sha!) survives intact and hydrates bit-for-bit.
    assert_eq!(
        store.get_attachment_blob(&ok_sha).unwrap().unwrap().1,
        ok_raw
    );
    assert_eq!(
        store
            .get_attachment_blob(&missing_link_sha)
            .unwrap()
            .unwrap()
            .1,
        missing_link_raw
    );
    assert_eq!(
        store.get_attachment_blob(&swapped_sha).unwrap().unwrap().1,
        swapped_raw
    );
    assert!(
        store
            .get_attachment_blob(&stale_only_sha)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_attachment_blob(&unlinked_orphan_sha)
            .unwrap()
            .is_none()
    );
    assert_eq!(link_count(&db_path), 3);

    // Dangling reference in messages.attachments_json was preserved non-destructively.
    assert_eq!(raw_attachments_json(&db_path, m_dangling.id), dangling_json);

    // Follow-up audit shows zero repairable issues; second GC is an idempotent no-op.
    let after = audit_attachment_blobs(&store).unwrap();
    assert!(!after.has_repairable_issues());
    assert_eq!(after.total_blobs, 3);
    assert_eq!(after.total_links, 3);
    assert_eq!(after.dangling_blob_refs, 1);

    let second_gc = gc_attachment_blobs(&store).unwrap();
    assert_eq!(second_gc.links_rebuilt, 0);
    assert_eq!(second_gc.stale_links_removed, 0);
    assert_eq!(second_gc.orphaned_blobs_deleted, 0);
    assert_eq!(second_gc.reclaimed_bytes, 0);

    // Secure delete + maintenance purges deleted orphan bytes completely from disk.
    StorageMaintenance::new()
        .run(&Arc::downgrade(&store), &IntegrityCheckCancel::new())
        .unwrap();
    assert_eq!(count_byte_occurrences(&db_path, b"STALE-ORPHAN-982"), 0);
    assert_eq!(count_byte_occurrences(&db_path, b"UNLINKED-ORPHAN-982"), 0);
    quick_check_store(&store).unwrap();
}

#[test]
fn gc_preserves_blobs_referenced_by_branches_drafts_arena_and_unreadable_messages() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("live_retention.db");
    let store = open_store(&db_path);

    let conv = Conversation::new("Branch & Draft Protection");
    store.create_conversation(&conv).unwrap();

    let active_raw = make_payload(2048, 10, b"ACTIVE-BRANCH");
    let inactive_branch_raw = make_payload(2048, 11, b"INACTIVE-BRANCH");
    let draft_raw = make_payload(2048, 12, b"DRAFT-BLOB");
    let arena_raw = make_payload(2048, 13, b"ARENA-BLOB");
    let unreadable_raw = make_payload(2048, 14, b"UNREADABLE-BLOB");
    let true_orphan_raw = make_payload(2048, 15, b"TRUE-ORPHAN");

    let active_sha = sha256_hex(&active_raw);
    let inactive_sha = sha256_hex(&inactive_branch_raw);
    let draft_sha = sha256_hex(&draft_raw);
    let arena_sha = sha256_hex(&arena_raw);
    let unreadable_sha = sha256_hex(&unreadable_raw);
    let true_orphan_sha = sha256_hex(&true_orphan_raw);

    // Root -> sibling branch A (inactive) and sibling branch B (active).
    let root = Message::user(conv.id, None, "root");
    let mut branch_a = Message::user(conv.id, Some(root.id), "inactive branch");
    branch_a
        .attachments
        .push(image_attachment("branch_a.png", &inactive_branch_raw));
    let mut branch_b = Message::user(conv.id, Some(root.id), "active branch");
    branch_b
        .attachments
        .push(image_attachment("branch_b.png", &active_raw));
    let mut unreadable_msg = Message::user(conv.id, Some(branch_b.id), "corrupt json row");
    unreadable_msg
        .attachments
        .push(image_attachment("corrupt.png", &unreadable_raw));

    for msg in [&root, &branch_a, &branch_b, &unreadable_msg] {
        store.insert_message(msg).unwrap();
    }
    store.set_active_leaf(conv.id, Some(branch_b.id)).unwrap();

    // Save a composer draft referencing draft_sha and an arena session referencing arena_sha.
    let draft_att = Attachment {
        id: AttachmentId::new(),
        name: "draft.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: draft_raw.len() as u64,
        path: None,
        data_base64: None,
        blob_sha256: Some(draft_sha.clone()),
    };
    store
        .save_composer_draft(
            Some(conv.id),
            &UnsentDraft {
                text: "unsent".into(),
                attachments: vec![draft_att],
            },
            true,
        )
        .unwrap();

    let mut col = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    col.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "arena.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: arena_raw.len() as u64,
        path: None,
        data_base64: None,
        blob_sha256: Some(arena_sha.clone()),
    });
    let session = ArenaSession::new("compare", vec![col]).unwrap();
    store.save_arena_session(&session).unwrap();

    // Insert draft_sha, arena_sha, true_orphan_sha directly into attachment_blobs and corrupt
    // unreadable_msg.attachments_json (keeping its link row intact).
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        for (sha, bytes) in [
            (&draft_sha, &draft_raw),
            (&arena_sha, &arena_raw),
            (&true_orphan_sha, &true_orphan_raw),
        ] {
            conn.execute(
                "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
                 VALUES (?1, 'image/png', ?2, ?3)",
                params![sha, bytes.len() as i64, bytes],
            )
            .unwrap();
        }
        conn.execute(
            "UPDATE messages SET attachments_json = '{not-json' WHERE id = ?1",
            params![unreadable_msg.id.to_string()],
        )
        .unwrap();
    }

    let gc = gc_attachment_blobs(&store).unwrap();
    assert_eq!(gc.audit.unreadable_messages, 1);
    assert_eq!(gc.orphaned_blobs_deleted, 1);
    assert_eq!(gc.reclaimed_bytes, true_orphan_raw.len() as u64);

    // All 5 protected blobs must remain intact; only true_orphan_sha is deleted.
    for (label, sha, expected) in [
        ("active branch", &active_sha, &active_raw),
        ("inactive branch", &inactive_sha, &inactive_branch_raw),
        ("composer draft", &draft_sha, &draft_raw),
        ("arena session", &arena_sha, &arena_raw),
        ("unreadable message", &unreadable_sha, &unreadable_raw),
    ] {
        let blob = store
            .get_attachment_blob(sha)
            .unwrap()
            .unwrap_or_else(|| panic!("{label} blob must not be deleted by GC"));
        assert_eq!(&blob.1, expected, "{label} bytes mismatch");
    }
    assert!(
        store
            .get_attachment_blob(&true_orphan_sha)
            .unwrap()
            .is_none()
    );
    quick_check_store(&store).unwrap();
}

#[test]
fn single_branch_and_bulk_deletes_gc_unreferenced_blobs_and_retain_shared_refs() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("delete_gc.db");
    let store = open_store(&db_path);

    let shared_raw = make_payload(4096, 20, b"SHARED-ACROSS-CHATS");
    let c1_only_raw = make_payload(4096, 21, b"C1-ONLY");
    let c2_only_raw = make_payload(4096, 22, b"C2-ONLY");
    let c3_only_raw = make_payload(4096, 23, b"C3-ONLY");
    let branch_only_raw = make_payload(4096, 24, b"BRANCH-ONLY");

    let shared_sha = sha256_hex(&shared_raw);
    let c1_sha = sha256_hex(&c1_only_raw);
    let c2_sha = sha256_hex(&c2_only_raw);
    let c3_sha = sha256_hex(&c3_only_raw);
    let branch_sha = sha256_hex(&branch_only_raw);

    let c1 = Conversation::new("Chat 1");
    let c2 = Conversation::new("Chat 2");
    let c3 = Conversation::new("Chat 3");
    for conv in [&c1, &c2, &c3] {
        store.create_conversation(conv).unwrap();
    }

    let mut m1_root = Message::user(c1.id, None, "c1 root");
    m1_root.attachments = vec![
        image_attachment("shared.png", &shared_raw),
        image_attachment("c1.png", &c1_only_raw),
    ];
    let mut m1_branch = Message::user(c1.id, Some(m1_root.id), "c1 branch");
    m1_branch.attachments = vec![
        image_attachment("branch.png", &branch_only_raw),
        image_attachment("shared2.png", &shared_raw),
    ];
    let mut m2 = Message::user(c2.id, None, "c2");
    m2.attachments = vec![
        image_attachment("shared.png", &shared_raw),
        image_attachment("c2.png", &c2_only_raw),
    ];
    let mut m3 = Message::user(c3.id, None, "c3");
    m3.attachments = vec![
        image_attachment("shared.png", &shared_raw),
        image_attachment("c3.png", &c3_only_raw),
    ];
    for msg in [&m1_root, &m1_branch, &m2, &m3] {
        store.insert_message(msg).unwrap();
    }

    // 1. Branch subtree delete GCs branch-only blob immediately while keeping shared blob.
    let deleted_nodes = store
        .delete_message_subtree(m1_branch.id, Some(m1_root.id), None, None)
        .unwrap();
    assert_eq!(deleted_nodes, 1);
    assert!(store.get_attachment_blob(&branch_sha).unwrap().is_none());
    assert!(store.get_attachment_blob(&shared_sha).unwrap().is_some());
    assert!(audit_attachment_blobs(&store).unwrap().is_consistent());

    // 2. Single conversation delete GCs c1-only blob while retaining shared blob for c2 & c3.
    assert!(store.delete_conversation(c1.id).unwrap());
    assert!(store.get_attachment_blob(&c1_sha).unwrap().is_none());
    assert!(store.get_attachment_blob(&shared_sha).unwrap().is_some());
    assert!(audit_attachment_blobs(&store).unwrap().is_consistent());

    // 3. Bulk delete removes remaining conversations and GCs c2, c3, and the shared blob.
    let bulk_deleted = store.bulk_delete_conversations(&[c2.id, c3.id]).unwrap();
    assert_eq!(bulk_deleted.len(), 2);
    for sha in [&shared_sha, &c2_sha, &c3_sha] {
        assert!(store.get_attachment_blob(sha).unwrap().is_none());
    }
    let final_audit = audit_attachment_blobs(&store).unwrap();
    assert!(final_audit.is_consistent());
    assert_eq!(final_audit.total_blobs, 0);
    assert_eq!(final_audit.total_links, 0);
    quick_check_store(&store).unwrap();
}

#[test]
fn storage_maintenance_pass_repairs_links_gcs_orphans_and_reclaims_space() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("maintenance_gc.db");
    let store = open_store(&db_path);

    let conv = Conversation::new("Maintenance GC");
    store.create_conversation(&conv).unwrap();
    let kept_raw = make_payload(8192, 30, b"MAINT-KEPT-982");
    let orphan_raw = make_payload(256 * 1024, 31, b"MAINT-ORPHAN-982");
    let kept_sha = sha256_hex(&kept_raw);
    let orphan_sha = sha256_hex(&orphan_raw);

    let mut msg = Message::user(conv.id, None, "kept");
    msg.attachments
        .push(image_attachment("kept.png", &kept_raw));
    store.insert_message(&msg).unwrap();
    checkpoint_store_wal(&store).unwrap();

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        conn.execute(
            "DELETE FROM message_attachment_blobs WHERE message_id = ?1",
            params![msg.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
             VALUES (?1, 'image/png', ?2, ?3)",
            params![orphan_sha, orphan_raw.len() as i64, orphan_raw],
        )
        .unwrap();
    }
    checkpoint_store_wal(&store).unwrap();
    assert!(count_byte_occurrences(&db_path, b"MAINT-ORPHAN-982") > 0);
    let size_before = std::fs::metadata(&db_path).unwrap().len();

    let mut maintenance = StorageMaintenance::new();
    let report = maintenance
        .run(&Arc::downgrade(&store), &IntegrityCheckCancel::new())
        .unwrap();
    assert_eq!(report.repaired_attachment_links, 1);
    assert_eq!(report.deleted_orphan_blobs, 1);
    assert!(report.released_pages > 0);
    assert!(report.deleted_data_is_gone(), "{report:?}");

    assert!(store.get_attachment_blob(&orphan_sha).unwrap().is_none());
    assert_eq!(
        store.get_attachment_blob(&kept_sha).unwrap().unwrap().1,
        kept_raw
    );
    assert_eq!(count_byte_occurrences(&db_path, b"MAINT-ORPHAN-982"), 0);
    assert!(std::fs::metadata(&db_path).unwrap().len() < size_before);
    assert!(audit_attachment_blobs(&store).unwrap().is_consistent());
}

#[test]
fn concurrent_inserts_and_gc_never_delete_live_attachments() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("concurrent_gc.db");
    let store = open_store(&db_path);
    let conv = Conversation::new("Concurrent GC");
    store.create_conversation(&conv).unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let gc_store = Arc::clone(&store);
    let gc_done = Arc::clone(&done);
    let gc_thread = thread::spawn(move || {
        while !gc_done.load(Ordering::Acquire) {
            let report = gc_attachment_blobs(&gc_store).unwrap();
            assert_eq!(
                report.orphaned_blobs_deleted, 0,
                "concurrent GC must never delete blobs from in-flight message inserts"
            );
            let _ = audit_attachment_blobs(&gc_store).unwrap();
        }
    });

    let mut expected = Vec::new();
    for i in 0..40u64 {
        let raw = make_payload(4096, 1000 + i, b"CONCURRENT-LIVE");
        let b64 = encode_base64(&raw);
        let mut msg = Message::user(conv.id, None, format!("msg {i}"));
        msg.attachments
            .push(image_attachment(&format!("img-{i}.png"), &raw));
        store.insert_message(&msg).unwrap();
        expected.push((msg.id, b64));
    }

    done.store(true, Ordering::Release);
    gc_thread.join().unwrap();

    for (msg_id, expected_b64) in expected {
        let loaded = store.get_message(msg_id).unwrap();
        assert_eq!(
            loaded.attachments[0].data_base64.as_deref(),
            Some(expected_b64.as_str())
        );
    }
    let audit = audit_attachment_blobs(&store).unwrap();
    assert!(audit.is_consistent());
    assert_eq!(audit.total_blobs, 40);
    assert_eq!(audit.total_links, 40);
}

#[test]
fn manual_compaction_upgrades_legacy_db_and_validates_space_requirements() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_manual.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA secure_delete = OFF;
             PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                 version INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL, applied_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        for migration in MIGRATIONS.iter().filter(|m| m.version <= 8) {
            conn.execute_batch(migration.sql).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations VALUES (?1, ?2, 0)",
                params![migration.version, migration.name],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('old-secret', 'Secret', 0, 0)",
            [],
        )
        .unwrap();
        for i in 0..100 {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, role, content, status_json, created_at)
                 VALUES (?1, 'old-secret', 'user', ?2, '{\"status\":\"complete\"}', 0)",
                params![
                    format!("s-{i}"),
                    format!("LEGACYREMNANT982 {}", "padding ".repeat(80))
                ],
            )
            .unwrap();
        }
        conn.execute("DELETE FROM conversations WHERE id = 'old-secret'", [])
            .unwrap();
    }

    let store = open_store(&path);
    let status = store.compaction_status().unwrap();
    assert!(status.legacy_compaction_needed);
    let (req_db, req_tmp) = required_compaction_space(MAX_COMPACTION_BYTES + 4096);
    assert!(req_db > 2 * MAX_COMPACTION_BYTES + COMPACTION_SPACE_MARGIN);
    assert!(req_tmp > MAX_COMPACTION_BYTES + COMPACTION_SPACE_MARGIN);

    let report =
        compact_database_with_space_probe(&store, &IntegrityCheckCancel::new(), |_| Ok(u64::MAX))
            .unwrap();
    assert_eq!(report.outcome, CompactionOutcome::Completed);
    assert!(report.wal_truncated);
    assert_eq!(count_byte_occurrences(&path, b"LEGACYREMNANT982"), 0);
    assert!(!store.compaction_status().unwrap().legacy_compaction_needed);
    quick_check_store(&store).unwrap();
}

#[test]
fn readonly_audit_and_validation_reject_non_shale_files_symlinks_and_symlinked_sidecars() {
    let dir = tempdir().unwrap();

    // 1. Empty file, plain text file, unrelated SQLite DB, and directory.
    let empty_path = dir.path().join("empty.db");
    std::fs::write(&empty_path, b"").unwrap();
    let text_path = dir.path().join("notes.txt");
    let text_bytes = b"plain text note that must never be modified\n";
    std::fs::write(&text_path, text_bytes).unwrap();
    let foreign_path = dir.path().join("other.db");
    {
        let conn = Connection::open(&foreign_path).unwrap();
        conn.execute_batch("CREATE TABLE notes(x TEXT); INSERT INTO notes VALUES ('keep');")
            .unwrap();
    }
    let foreign_bytes_before = std::fs::read(&foreign_path).unwrap();
    let subdir = dir.path().join("folder.db");
    std::fs::create_dir(&subdir).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&empty_path, &text_path, &foreign_path] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
    }

    for path in [&empty_path, &text_path, &foreign_path, &subdir] {
        assert!(
            audit_attachment_blobs_readonly_path(path).is_err(),
            "audit_attachment_blobs_readonly_path must reject {}",
            path.display()
        );
        assert!(
            shale_store::validate_existing_shale_database_readonly(path).is_err(),
            "validate_existing_shale_database_readonly must reject {}",
            path.display()
        );
    }

    assert!(std::fs::read(&empty_path).unwrap().is_empty());
    assert_eq!(std::fs::read(&text_path).unwrap(), text_bytes);
    assert_eq!(std::fs::read(&foreign_path).unwrap(), foreign_bytes_before);
    for suffix in ["-wal", "-shm", "-journal"] {
        for base in [&empty_path, &text_path, &foreign_path] {
            let mut sidecar = base.as_os_str().to_os_string();
            sidecar.push(suffix);
            assert!(
                std::fs::symlink_metadata(PathBuf::from(sidecar)).is_err(),
                "read-only validation must not create {suffix} sidecar for {}",
                base.display()
            );
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for path in [&empty_path, &text_path, &foreign_path] {
            let mode = std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o644, "permissions changed for {}", path.display());
        }
    }

    // 2. Unix symlinks (DB path and -wal/-shm/-journal sidecars, both live and dangling) and FIFO.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let valid_db = dir.path().join("valid_shale.db");
        {
            let store = open_store(&valid_db);
            checkpoint_store_wal(&store).unwrap();
        }
        assert!(shale_store::validate_existing_shale_database_readonly(&valid_db).is_ok());
        assert!(audit_attachment_blobs_readonly_path(&valid_db).is_ok());

        // Symlink DB path.
        let link_db = dir.path().join("symlink_shale.db");
        symlink(&valid_db, &link_db).unwrap();
        assert!(audit_attachment_blobs_readonly_path(&link_db).is_err());
        assert!(shale_store::validate_existing_shale_database_readonly(&link_db).is_err());

        // Symlinked sidecars pointing to a victim file and dangling targets.
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"do not touch").unwrap();
        let dangling_target = dir.path().join("nonexistent_target");
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar_os = valid_db.as_os_str().to_os_string();
            sidecar_os.push(suffix);
            let sidecar = PathBuf::from(sidecar_os);
            let _ = std::fs::remove_file(&sidecar);

            for target in [&victim, &dangling_target] {
                symlink(target, &sidecar).unwrap();
                assert!(
                    audit_attachment_blobs_readonly_path(&valid_db).is_err(),
                    "audit_attachment_blobs_readonly_path must reject symlinked {suffix}"
                );
                assert!(
                    shale_store::validate_existing_shale_database_readonly(&valid_db).is_err(),
                    "validate_existing_shale_database_readonly must reject symlinked {suffix}"
                );
                std::fs::remove_file(&sidecar).unwrap();
            }
        }
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not touch");

        // Named pipe (FIFO) must be rejected immediately without blocking.
        let fifo_path = dir.path().join("pipe.db");
        if std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .is_ok_and(|s| s.success())
        {
            assert!(audit_attachment_blobs_readonly_path(&fifo_path).is_err());
            assert!(shale_store::validate_existing_shale_database_readonly(&fifo_path).is_err());
        }
    }
}
