//! Regression and performance tests for issue #648: content-addressed raw BLOB
//! storage for message attachments.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, params};
use sha2::{Digest as _, Sha256};
use shale_core::library::LibraryImportChoices;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, HtmlExportOptions, Message,
    SavePermission, SecretKey, decode_base64, encode_base64,
};
use shale_store::export::parse_conversation_json;
use shale_store::{
    ExistingFile, IntegrityCheckCancel, LibraryExportOutcome, MemorySecretStore,
    StorageMaintenance, Store, StoreError, backup_database_file, checkpoint_store_wal,
    export_conversation_html, export_conversation_json, migrations, quick_check_store,
    restore_database_from_backup, salvage_database,
};
use tempfile::tempdir;

fn open_store(path: &Path) -> Arc<Store> {
    Arc::new(Store::open(path, Arc::new(MemorySecretStore::new())).unwrap())
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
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

/// Generates deterministic, incompressible pseudo-random bytes so file size
/// reflects true byte storage rather than accidental compression or repetition.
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

fn image_attachment(name: &str, mime: &str, raw: &[u8]) -> Attachment {
    Attachment {
        id: AttachmentId::new(),
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        kind: AttachmentKind::Image,
        size_bytes: raw.len() as u64,
        path: None,
        data_base64: Some(encode_base64(raw)),
        blob_sha256: None,
    }
}

fn blob_rows(path: &Path) -> Vec<(String, String, i64, Vec<u8>, i64)> {
    let conn = Connection::open(path).unwrap();
    conn.prepare(
        "SELECT b.sha256, b.mime, b.size, b.bytes,
                (SELECT COUNT(*) FROM message_attachment_blobs m WHERE m.sha256 = b.sha256)
         FROM attachment_blobs b
         ORDER BY b.sha256",
    )
    .unwrap()
    .query_map([], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .unwrap()
    .collect::<Result<_, _>>()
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

fn run_maintenance(store: &Arc<Store>) {
    StorageMaintenance::new()
        .run(&Arc::downgrade(store), &IntegrityCheckCancel::new())
        .unwrap();
}

#[test]
fn deduplicates_identical_blobs_across_messages_branches_and_conversations() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let store = open_store(&db_path);

    // 512 KB raw (~683 KB base64); 5 inline base64 copies would exceed 3.4 MB.
    let raw = make_payload(512 * 1024, 648, b"DEDUP-MARKER-648");
    let b64 = encode_base64(&raw);
    let expected_sha = sha256_hex(&raw);

    let conv1 = Conversation::new("Chat 1");
    let conv2 = Conversation::new("Chat 2");
    let conv3 = Conversation::new("Chat 3");
    store.create_conversation(&conv1).unwrap();
    store.create_conversation(&conv2).unwrap();
    store.create_conversation(&conv3).unwrap();

    checkpoint_store_wal(&store).unwrap();
    let baseline_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());

    // Two identical attachments on the same message must count as a single message link.
    let mut m1 = Message::user(conv1.id, None, "First with duplicate");
    m1.attachments = vec![
        image_attachment("a1.png", "image/png", &raw),
        image_attachment("a2.png", "image/png", &raw),
    ];
    let mut m2 = Message::user(conv1.id, Some(m1.id), "Second in chat 1");
    m2.attachments = vec![image_attachment("b.png", "image/webp", &raw)];
    let mut m3 = Message::user(conv2.id, None, "Third in chat 2");
    m3.attachments = vec![image_attachment("c.png", "image/png", &raw)];
    let mut m4 = Message::user(conv2.id, Some(m3.id), "Fourth in chat 2");
    m4.attachments = vec![image_attachment("d.png", "image/png", &raw)];
    let mut m5 = Message::user(conv3.id, None, "Fifth in chat 3");
    m5.attachments = vec![image_attachment("e.png", "image/png", &raw)];

    store.insert_message(&m1).unwrap();
    checkpoint_store_wal(&store).unwrap();
    let after_one_bytes = std::fs::metadata(&db_path).unwrap().len();
    for msg in [&m2, &m3, &m4, &m5] {
        store.insert_message(msg).unwrap();
    }
    checkpoint_store_wal(&store).unwrap();

    // Exactly one deduplicated raw blob row exists with refcount == 5 distinct messages.
    let rows = blob_rows(&db_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, expected_sha);
    assert_eq!(rows[0].2 as usize, raw.len());
    assert_eq!(rows[0].3, raw);
    assert_eq!(rows[0].4, 5);
    assert_eq!(link_count(&db_path), 5);

    // Main DB file grows by ~1x raw bytes (+ metadata/page overhead), far below 5x base64 (~3.4 MB),
    // and copies 2..=5 add negligible space.
    let after_five_bytes = std::fs::metadata(&db_path).unwrap().len();
    let growth_bytes = after_five_bytes.saturating_sub(baseline_bytes);
    let extra_copies_bytes = after_five_bytes.saturating_sub(after_one_bytes);
    assert!(
        growth_bytes < (raw.len() as u64) + 128 * 1024,
        "expected ~1x raw blob growth, got {growth_bytes} bytes for {} raw bytes (5x base64 would be ~{} bytes)",
        raw.len(),
        (b64.len() as u64) * 5
    );
    assert!(
        extra_copies_bytes < 64 * 1024,
        "expected deduplicated extra copies to add <64 KB, got {extra_copies_bytes} bytes"
    );

    // messages.attachments_json stores only metadata + blob_sha256, never base64.
    for msg in [&m1, &m2, &m3, &m4, &m5] {
        let json = raw_attachments_json(&db_path, msg.id);
        assert!(json.contains(&expected_sha));
        assert!(!json.contains("data_base64"));
        assert!(!json.contains(&b64[..32]));
    }

    // Per-message mime_type metadata is preserved even when the blob bytes are shared.
    let hydrated_m2 = store.get_message(m2.id).unwrap();
    assert_eq!(hydrated_m2.attachments[0].mime_type, "image/webp");
    assert_eq!(hydrated_m2.attachments[0].blob_sha256, None);
    assert_eq!(
        hydrated_m2.attachments[0].data_base64.as_deref(),
        Some(b64.as_str())
    );

    // load_tree returns lazy blob references; forking from a lazy tree shares the blob.
    let lazy_tree = store.load_tree(conv1.id).unwrap();
    let lazy_m1 = lazy_tree.get(m1.id).unwrap();
    assert!(
        lazy_m1
            .attachments
            .iter()
            .all(|att| att.data_base64.is_none()
                && att.blob_sha256.as_deref() == Some(&expected_sha))
    );
    let fork = lazy_tree.fork_from(m2.id, "Forked").unwrap();
    let fork_id = fork.conversation().id;
    store.save_tree(&fork).unwrap();
    assert_eq!(blob_rows(&db_path).len(), 1);
    assert_eq!(blob_rows(&db_path)[0].4, 7);

    let mut reloaded_fork = store.load_tree(fork_id).unwrap();
    store.hydrate_tree(&mut reloaded_fork).unwrap();
    for msg in reloaded_fork.all_messages() {
        for att in &msg.attachments {
            assert_eq!(att.blob_sha256, None);
            assert_eq!(att.data_base64.as_deref(), Some(b64.as_str()));
        }
    }

    // Forged missing blob_sha256 is rejected with StoreError::Corrupt.
    let mut forged = Message::user(conv3.id, Some(m5.id), "Forged hash");
    forged.attachments.push(Attachment {
        id: AttachmentId::new(),
        name: "forged.png".into(),
        mime_type: "image/png".into(),
        kind: AttachmentKind::Image,
        size_bytes: 10,
        path: None,
        data_base64: None,
        blob_sha256: Some("0".repeat(64)),
    });
    assert!(matches!(
        store.insert_message(&forged),
        Err(StoreError::Corrupt { .. })
    ));

    // Updating a nonexistent message with an attachment returns NotFound (not an FK error).
    let missing = Message::user(conv3.id, None, "Does not exist");
    let mut missing_with_att = missing;
    missing_with_att
        .attachments
        .push(image_attachment("x.png", "image/png", b"unique-x-bytes"));
    assert!(matches!(
        store.update_message(&missing_with_att),
        Err(StoreError::NotFound { .. })
    ));

    // Updating a message to remove one attachment while keeping another deletes only the removed blob.
    let other_raw = make_payload(1024, 999, b"OTHER-REMOVE-ME");
    let other_sha = sha256_hex(&other_raw);
    let mut updated = store.get_message(m5.id).unwrap();
    updated
        .attachments
        .push(image_attachment("other.png", "image/png", &other_raw));
    store.update_message(&updated).unwrap();
    assert_eq!(blob_rows(&db_path).len(), 2);

    updated.attachments.retain(|att| att.name == "e.png");
    store.update_message(&updated).unwrap();
    let rows = blob_rows(&db_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, expected_sha);
    assert_eq!(rows[0].4, 7);
    assert!(store.get_attachment_blob(&other_sha).unwrap().is_none());

    quick_check_store(&store).unwrap();
}

#[test]
fn load_tree_time_is_independent_of_attachment_bytes() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let store = open_store(&db_path);

    let small_conv = Conversation::new("Small attachment");
    let large_conv = Conversation::new("Large attachment");
    store.create_conversation(&small_conv).unwrap();
    store.create_conversation(&large_conv).unwrap();

    let small_bytes = make_payload(64, 1, b"");
    let large_bytes = make_payload(4 * 1024 * 1024, 2, b"");

    let mut small_msg = Message::user(small_conv.id, None, "tiny");
    small_msg
        .attachments
        .push(image_attachment("tiny.png", "image/png", &small_bytes));
    store.insert_message(&small_msg).unwrap();

    let mut large_msg = Message::user(large_conv.id, None, "huge");
    large_msg
        .attachments
        .push(image_attachment("huge.png", "image/png", &large_bytes));
    store.insert_message(&large_msg).unwrap();

    let small_json_len = raw_attachments_json(&db_path, small_msg.id).len();
    let large_json_len = raw_attachments_json(&db_path, large_msg.id).len();
    assert!(
        large_json_len < 512 && large_json_len.abs_diff(small_json_len) < 64,
        "metadata JSON should be independent of payload size: small={small_json_len}, large={large_json_len}"
    );

    let measure_median = |conv_id| {
        let _warm = store.load_tree(conv_id).unwrap();
        let mut samples = Vec::with_capacity(15);
        for _ in 0..15 {
            let start = Instant::now();
            let tree = store.load_tree(conv_id).unwrap();
            let elapsed = start.elapsed();
            let msg = tree.all_messages().next().unwrap();
            assert!(msg.attachments[0].data_base64.is_none());
            assert!(msg.attachments[0].blob_sha256.is_some());
            samples.push(elapsed);
        }
        samples.sort();
        samples[samples.len() / 2]
    };

    let small_median = measure_median(small_conv.id);
    let large_median = measure_median(large_conv.id);
    assert!(
        large_median < Duration::from_millis(50)
            && large_median <= small_median.saturating_mul(5) + Duration::from_millis(10),
        "load_tree should not read multi-MB attachment blobs: small={small_median:?}, large={large_median:?}"
    );
}

#[test]
fn deleting_messages_and_conversations_garbage_collects_and_zeroes_blobs() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shale.db");
    let store = open_store(&db_path);

    let marker = b"SECRET_RAW_BLOB_MARKER_648_XYZZY";
    let secret = make_payload(64 * 1024, 500, marker);
    let secret_sha = sha256_hex(&secret);

    let conv_a = Conversation::new("Conv A");
    let conv_b = Conversation::new("Conv B");
    store.create_conversation(&conv_a).unwrap();
    store.create_conversation(&conv_b).unwrap();

    let mut a1 = Message::user(conv_a.id, None, "a1");
    a1.attachments
        .push(image_attachment("s1.png", "image/png", &secret));
    let mut a2 = Message::user(conv_a.id, Some(a1.id), "a2");
    a2.attachments
        .push(image_attachment("s2.png", "image/png", &secret));
    let mut b1 = Message::user(conv_b.id, None, "b1");
    b1.attachments
        .push(image_attachment("s3.png", "image/png", &secret));

    store.insert_message(&a1).unwrap();
    store.insert_message(&a2).unwrap();
    store.insert_message(&b1).unwrap();
    assert_eq!(blob_rows(&db_path)[0].4, 3);
    checkpoint_store_wal(&store).unwrap();
    assert!(count_byte_occurrences(&db_path, marker) >= 1);

    // Deleting one message leaves the shared blob intact for remaining references.
    store
        .delete_message_subtree(a2.id, Some(a1.id), None, None)
        .unwrap();
    assert_eq!(blob_rows(&db_path)[0].4, 2);
    assert!(store.get_attachment_blob(&secret_sha).unwrap().is_some());

    // Deleting conv_a drops one more reference; conv_b still has the full payload.
    assert!(store.delete_conversation(conv_a.id).unwrap());
    assert_eq!(blob_rows(&db_path)[0].4, 1);
    assert_eq!(
        store.get_attachment_blob(&secret_sha).unwrap().unwrap().1,
        secret
    );

    // Deleting conv_b deletes the last link and cascades/purges the blob row.
    assert!(store.delete_conversation(conv_b.id).unwrap());
    assert!(blob_rows(&db_path).is_empty());
    assert_eq!(link_count(&db_path), 0);

    checkpoint_store_wal(&store).unwrap();
    run_maintenance(&store);
    checkpoint_store_wal(&store).unwrap();
    assert_eq!(
        count_byte_occurrences(&db_path, marker),
        0,
        "deleted blob bytes must not survive in database or WAL"
    );

    // Removing the last reference via update_message also garbage-collects and zeroes bytes.
    let marker2 = b"SECRET_UPDATE_BLOB_MARKER_648_Q";
    let secret2 = make_payload(32 * 1024, 501, marker2);
    let conv_c = Conversation::new("Conv C");
    store.create_conversation(&conv_c).unwrap();
    let mut c1 = Message::user(conv_c.id, None, "c1");
    c1.attachments
        .push(image_attachment("s4.png", "image/png", &secret2));
    store.insert_message(&c1).unwrap();
    checkpoint_store_wal(&store).unwrap();
    assert!(count_byte_occurrences(&db_path, marker2) >= 1);

    c1.attachments.clear();
    store.update_message(&c1).unwrap();
    assert!(blob_rows(&db_path).is_empty());
    checkpoint_store_wal(&store).unwrap();
    run_maintenance(&store);
    checkpoint_store_wal(&store).unwrap();
    assert_eq!(count_byte_occurrences(&db_path, marker2), 0);
}

#[test]
fn legacy_v25_inline_base64_migrates_and_preserves_malformed_rows() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy_v25.db");

    let valid_raw = make_payload(4096, 25, b"MIGRATED-V25");
    let valid_b64 = encode_base64(&valid_raw);
    let expected_sha = sha256_hex(&valid_raw);

    let conv = Conversation::new("Legacy V25");
    let m1 = Message::user(conv.id, None, "dup 1");
    let m2 = Message::user(conv.id, Some(m1.id), "dup 2");
    let m3 = Message::user(conv.id, Some(m2.id), "malformed inline");
    let m4 = Message::user(conv.id, Some(m3.id), "corrupt json");

    let valid_json =
        serde_json::to_string(&vec![image_attachment("v.png", "image/png", &valid_raw)]).unwrap();
    let malformed_json = serde_json::to_string(&vec![
        Attachment {
            id: AttachmentId::new(),
            name: "empty.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 0,
            path: None,
            data_base64: Some(String::new()),
            blob_sha256: None,
        },
        Attachment {
            id: AttachmentId::new(),
            name: "bad.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 12,
            path: None,
            data_base64: Some("not valid base64!!!".into()),
            blob_sha256: None,
        },
    ])
    .unwrap();

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("fixtures/schema_v25.sql"))
            .unwrap();
        conn.create_scalar_function(
            "shale_fts_text",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
             VALUES (?1, ?2, 0, 1000, 2000, ?3)",
            params![conv.id.to_string(), conv.title, m4.id.to_string()],
        )
        .unwrap();
        for (idx, (msg, att_json)) in [
            (&m1, valid_json.as_str()),
            (&m2, valid_json.as_str()),
            (&m3, malformed_json.as_str()),
            (&m4, "{broken"),
        ]
        .into_iter()
        .enumerate()
        {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, parent_id, role, content,
                                       attachments_json, status_json, created_at)
                 VALUES (?1, ?2, ?3, 'user', ?4, ?5, '{\"status\":\"complete\"}', ?6)",
                params![
                    msg.id.to_string(),
                    conv.id.to_string(),
                    msg.parent_id.map(|id| id.to_string()),
                    msg.content,
                    att_json,
                    1000 + idx as i64,
                ],
            )
            .unwrap();
        }
        assert_eq!(migrations::current_version(&conn).unwrap(), 25);
    }

    let store = open_store(&db_path);
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );

    let rows = blob_rows(&db_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, expected_sha);
    assert_eq!(rows[0].3, valid_raw);
    assert_eq!(rows[0].4, 2);
    assert_eq!(link_count(&db_path), 2);

    for id in [m1.id, m2.id] {
        let raw_json = raw_attachments_json(&db_path, id);
        assert!(raw_json.contains(&expected_sha));
        assert!(!raw_json.contains("data_base64"));

        let hydrated = store.get_message(id).unwrap();
        assert_eq!(hydrated.attachments[0].blob_sha256, None);
        assert_eq!(
            hydrated.attachments[0].data_base64.as_deref(),
            Some(valid_b64.as_str())
        );
    }

    let kept = store.get_message(m3.id).unwrap();
    assert_eq!(kept.attachments.len(), 2);
    assert_eq!(kept.attachments[0].data_base64.as_deref(), Some(""));
    assert_eq!(
        kept.attachments[1].data_base64.as_deref(),
        Some("not valid base64!!!")
    );
    assert!(kept.attachments.iter().all(|att| att.blob_sha256.is_none()));

    // Damaged non-JSON row was left untouched so upgrade did not abort.
    assert_eq!(raw_attachments_json(&db_path, m4.id), "{broken");
}

#[test]
fn backup_and_restore_preserve_attachment_blobs() {
    let dir = tempdir().unwrap();
    let src_path = dir.path().join("src.db");
    let backup_path = dir.path().join("backup.db");
    let restored_path = dir.path().join("restored.db");

    let raw = make_payload(16 * 1024, 305, b"BACKUP-BLOB");
    let b64 = encode_base64(&raw);
    let sha = sha256_hex(&raw);

    let store = open_store(&src_path);
    let conv = Conversation::new("Backed up");
    store.create_conversation(&conv).unwrap();
    let mut msg = Message::user(conv.id, None, "pic");
    msg.attachments
        .push(image_attachment("pic.png", "image/png", &raw));
    store.insert_message(&msg).unwrap();
    drop(store);

    backup_database_file(&src_path, &backup_path, ExistingFile::Keep).unwrap();
    restore_database_from_backup(&backup_path, &restored_path).unwrap();

    let restored = open_store(&restored_path);
    let rows = blob_rows(&restored_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, sha);
    assert_eq!(rows[0].4, 1);
    assert_eq!(
        restored.get_message(msg.id).unwrap().attachments[0]
            .data_base64
            .as_deref(),
        Some(b64.as_str())
    );
    quick_check_store(&restored).unwrap();
}

#[test]
fn salvage_recovers_blobs_rebuilds_links_and_migrates_inline() {
    let dir = tempdir().unwrap();

    // Case A: V30 DB with broken links, orphan blob, and mixed dangling + inline message.
    let v30_path = dir.path().join("v30.db");
    let shared_raw = make_payload(8192, 502, b"SALVAGE-SHARED");
    let shared_sha = sha256_hex(&shared_raw);
    let inline_raw = make_payload(4096, 503, b"SALVAGE-INLINE");
    let inline_b64 = encode_base64(&inline_raw);
    let inline_sha = sha256_hex(&inline_raw);
    let orphan_raw = make_payload(2048, 504, b"SALVAGE-ORPHAN");
    let orphan_sha = sha256_hex(&orphan_raw);

    let store = open_store(&v30_path);
    let conv = Conversation::new("Salvage chat");
    store.create_conversation(&conv).unwrap();
    let mut m1 = Message::user(conv.id, None, "m1");
    m1.attachments
        .push(image_attachment("s1.png", "image/png", &shared_raw));
    let mut m2 = Message::user(conv.id, Some(m1.id), "m2");
    m2.attachments
        .push(image_attachment("s2.png", "image/png", &shared_raw));
    let m3 = Message::user(conv.id, Some(m2.id), "mixed");
    store.insert_message(&m1).unwrap();
    store.insert_message(&m2).unwrap();
    store.insert_message(&m3).unwrap();
    drop(store);

    {
        let conn = Connection::open(&v30_path).unwrap();
        let mixed_json = serde_json::to_string(&vec![
            Attachment {
                id: AttachmentId::new(),
                name: "lost.png".into(),
                mime_type: "image/png".into(),
                kind: AttachmentKind::Image,
                size_bytes: 100,
                path: None,
                data_base64: None,
                blob_sha256: Some("f".repeat(64)),
            },
            image_attachment("inline.png", "image/png", &inline_raw),
        ])
        .unwrap();
        // Simulate lost link table rows (without firing triggers) and plant an orphan blob.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET attachments_json = ?2 WHERE id = ?1",
            params![m3.id.to_string(), mixed_json],
        )
        .unwrap();
        conn.execute_batch("DELETE FROM message_attachment_blobs;")
            .unwrap();
        conn.execute(
            "INSERT INTO attachment_blobs (sha256, mime, size, bytes)
             VALUES (?1, 'image/png', ?2, ?3)",
            params![orphan_sha, orphan_raw.len() as i64, orphan_raw],
        )
        .unwrap();
    }

    let work_a = dir.path().join("work_a");
    std::fs::create_dir(&work_a).unwrap();
    let salvaged_a = salvage_database(&v30_path, &work_a).unwrap();
    let store_a = open_store(&salvaged_a.path);
    let rows_a = blob_rows(&salvaged_a.path);
    assert_eq!(rows_a.len(), 2);
    assert!(rows_a.iter().any(|r| r.0 == shared_sha && r.4 == 2));
    assert!(rows_a.iter().any(|r| r.0 == inline_sha && r.4 == 1));
    assert!(store_a.get_attachment_blob(&orphan_sha).unwrap().is_none());

    let m3_reloaded = store_a.get_message(m3.id).unwrap();
    assert_eq!(m3_reloaded.attachments[0].blob_sha256, None);
    assert_eq!(m3_reloaded.attachments[0].data_base64, None);
    assert_eq!(
        m3_reloaded.attachments[1].data_base64.as_deref(),
        Some(inline_b64.as_str())
    );
    quick_check_store(&store_a).unwrap();

    // Case B: Pre-V30 DB salvaged into V30 migrates inline base64 to attachment_blobs.
    let v25_path = dir.path().join("v25.db");
    let v25_raw = make_payload(4096, 505, b"SALVAGE-V25");
    let v25_b64 = encode_base64(&v25_raw);
    let v25_sha = sha256_hex(&v25_raw);
    let v25_conv = Conversation::new("Old chat");
    let v25_msg = Message::user(v25_conv.id, None, "old");
    {
        let conn = Connection::open(&v25_path).unwrap();
        conn.execute_batch(include_str!("fixtures/schema_v25.sql"))
            .unwrap();
        conn.create_scalar_function(
            "shale_fts_text",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
             VALUES (?1, ?2, 0, 1000, 1000, ?3)",
            params![
                v25_conv.id.to_string(),
                v25_conv.title,
                v25_msg.id.to_string()
            ],
        )
        .unwrap();
        let json = serde_json::to_string(&vec![image_attachment("old.png", "image/png", &v25_raw)])
            .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, parent_id, role, content,
                                   attachments_json, status_json, created_at)
             VALUES (?1, ?2, NULL, 'user', 'old', ?3, '{\"status\":\"complete\"}', 1000)",
            params![v25_msg.id.to_string(), v25_conv.id.to_string(), json],
        )
        .unwrap();
    }

    let work_b = dir.path().join("work_b");
    std::fs::create_dir(&work_b).unwrap();
    let salvaged_b = salvage_database(&v25_path, &work_b).unwrap();
    let store_b = open_store(&salvaged_b.path);
    let rows_b = blob_rows(&salvaged_b.path);
    assert_eq!(rows_b.len(), 1);
    assert_eq!(rows_b[0].0, v25_sha);
    assert_eq!(rows_b[0].4, 1);
    assert_eq!(
        store_b.get_message(v25_msg.id).unwrap().attachments[0]
            .data_base64
            .as_deref(),
        Some(v25_b64.as_str())
    );
    quick_check_store(&store_b).unwrap();
}

#[test]
fn export_import_html_library_and_sync_round_trip() {
    let dir = tempdir().unwrap();
    let mut raw = make_payload(8192, 777, b"ROUNDTRIP-648");
    raw[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    let b64 = encode_base64(&raw);
    let sha = sha256_hex(&raw);

    let src_path = dir.path().join("src.db");
    let src = open_store(&src_path);
    let conv = Conversation::new("Roundtrip");
    src.create_conversation(&conv).unwrap();
    let mut msg = Message::user(conv.id, None, "Here is an image");
    msg.attachments
        .push(image_attachment("rt.png", "image/png", &raw));
    src.insert_message(&msg).unwrap();

    // JSON and HTML exports from a hydrated tree carry data_base64 and never blob_sha256.
    let mut hydrated = src.load_tree(conv.id).unwrap();
    src.hydrate_tree(&mut hydrated).unwrap();
    let exported_json = export_conversation_json(&hydrated).unwrap();
    assert!(exported_json.contains(&b64));
    assert!(!exported_json.contains("blob_sha256"));

    // parse_conversation_json strips any forged blob_sha256 from untrusted imports.
    let mut forged_value: serde_json::Value = serde_json::from_str(&exported_json).unwrap();
    forged_value["messages"][0]["attachments"][0]["data_base64"] = serde_json::Value::Null;
    forged_value["messages"][0]["attachments"][0]["blob_sha256"] =
        serde_json::Value::String(sha.clone());
    let imported = parse_conversation_json(&forged_value.to_string()).unwrap();
    let imported_att = &imported.all_messages().next().unwrap().attachments[0];
    assert_eq!(imported_att.blob_sha256, None);
    assert_eq!(imported_att.data_base64, None);

    let html_opts = HtmlExportOptions {
        attachments: true,
        ..HtmlExportOptions::default()
    };
    let html = export_conversation_html(&hydrated, None, &html_opts, &|data| {
        Ok(Some(data.to_owned()))
    });
    assert!(html.html.contains(&b64));
    assert!(!html.html.contains("blob_sha256"));

    // Library export/import round-trips attachment bytes into destination attachment_blobs.
    let lib_path = dir.path().join("lib.shalelibrary");
    let cancel = AtomicBool::new(false);
    assert!(matches!(
        src.export_library(&lib_path, &SavePermission::CreateOnly, &cancel)
            .unwrap(),
        LibraryExportOutcome::Written(_)
    ));
    let dst_lib_path = dir.path().join("dst_lib.db");
    let dst_lib = open_store(&dst_lib_path);
    let preview = dst_lib.preview_library(&lib_path, &cancel).unwrap();
    dst_lib
        .import_library(
            &lib_path,
            &preview.file,
            LibraryImportChoices {
                replace_presets_and_prompts: false,
                apply_settings: false,
            },
            &|_| "endpoint:unused".to_owned(),
            &cancel,
        )
        .unwrap();
    let lib_rows = blob_rows(&dst_lib_path);
    assert_eq!(lib_rows.len(), 1);
    assert_eq!(lib_rows[0].0, sha);
    assert_eq!(lib_rows[0].4, 1);
    let imported_conv_id = dst_lib.list_conversations().unwrap()[0].id;
    let imported_tree = dst_lib.load_tree(imported_conv_id).unwrap();
    let imported_msg_id = imported_tree.all_messages().next().unwrap().id;
    let imported_msg = dst_lib.get_message(imported_msg_id).unwrap();
    assert_eq!(
        decode_base64(imported_msg.attachments[0].data_base64.as_deref().unwrap()).unwrap(),
        raw
    );
    assert!(!raw_attachments_json(&dst_lib_path, imported_msg_id).contains("data_base64"));

    // Multi-device sync round-trips hydrated bytes and stores raw BLOBs on the receiver.
    let shared = dir.path().join("shared");
    std::fs::create_dir(&shared).unwrap();
    let passphrase = SecretKey::new("correct horse battery");
    src.enable_sync(&shared, &passphrase).unwrap();
    src.run_sync(&|| false).unwrap();

    let dst_sync_path = dir.path().join("dst_sync.db");
    let dst_sync = open_store(&dst_sync_path);
    dst_sync.enable_sync(&shared, &passphrase).unwrap();
    dst_sync.run_sync(&|| false).unwrap();

    let sync_rows = blob_rows(&dst_sync_path);
    assert_eq!(sync_rows.len(), 1);
    assert_eq!(sync_rows[0].0, sha);
    assert_eq!(sync_rows[0].4, 1);
    assert!(!raw_attachments_json(&dst_sync_path, msg.id).contains("data_base64"));
    assert_eq!(
        dst_sync.get_message(msg.id).unwrap().attachments[0]
            .data_base64
            .as_deref(),
        Some(b64.as_str())
    );
    quick_check_store(&dst_sync).unwrap();
}

#[test]
fn legacy_migration_savepoint_leaves_no_orphan_blob_on_partial_corrupt_row() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("partial_corrupt_v25.db");
    let first_raw = make_payload(2048, 701, b"ORPHAN-GUARD");

    let conv = Conversation::new("Partial corrupt");
    let msg = Message::user(conv.id, None, "mixed corrupt");
    let bad_row_json = serde_json::to_string(&vec![
        image_attachment("ok.png", "image/png", &first_raw),
        Attachment {
            id: AttachmentId::new(),
            name: "bad_ref.png".into(),
            mime_type: "image/png".into(),
            kind: AttachmentKind::Image,
            size_bytes: 10,
            path: None,
            data_base64: None,
            blob_sha256: Some("not-a-valid-sha256".into()),
        },
    ])
    .unwrap();

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("fixtures/schema_v25.sql"))
            .unwrap();
        conn.create_scalar_function(
            "shale_fts_text",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversations (id, title, pinned, created_at, updated_at, active_leaf)
             VALUES (?1, ?2, 0, 1000, 1000, ?3)",
            params![conv.id.to_string(), conv.title, msg.id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages (id, conversation_id, parent_id, role, content,
                                   attachments_json, status_json, created_at)
             VALUES (?1, ?2, NULL, 'user', 'mixed corrupt', ?3, '{\"status\":\"complete\"}', 1000)",
            params![msg.id.to_string(), conv.id.to_string(), bad_row_json],
        )
        .unwrap();
    }

    let store = open_store(&db_path);
    assert_eq!(
        store.schema_version().unwrap(),
        migrations::latest_version()
    );
    assert!(
        blob_rows(&db_path).is_empty(),
        "savepoint rollback must prevent committing an orphan blob from the first valid entry"
    );
    assert_eq!(link_count(&db_path), 0);
    assert_eq!(raw_attachments_json(&db_path, msg.id), bad_row_json);
    quick_check_store(&store).unwrap();
}

#[test]
fn salvage_drops_stale_links_no_longer_referenced_in_attachments_json() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("stale_link.db");
    let raw_kept = make_payload(1024, 801, b"KEPT");
    let raw_stale = make_payload(1024, 802, b"STALE");
    let sha_kept = sha256_hex(&raw_kept);
    let sha_stale = sha256_hex(&raw_stale);

    let store = open_store(&db_path);
    let conv = Conversation::new("Stale link");
    store.create_conversation(&conv).unwrap();
    let mut m1 = Message::user(conv.id, None, "m1");
    m1.attachments
        .push(image_attachment("kept.png", "image/png", &raw_kept));
    let mut m2 = Message::user(conv.id, Some(m1.id), "m2");
    m2.attachments
        .push(image_attachment("stale.png", "image/png", &raw_stale));
    store.insert_message(&m1).unwrap();
    store.insert_message(&m2).unwrap();
    drop(store);

    {
        // Rewrite m2's attachments_json to [] with triggers disabled so both the message
        // and the stale blob + link row survive in SQLite despite diverging.
        let conn = Connection::open(&db_path).unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
            false,
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET attachments_json = '[]' WHERE id = ?1",
            params![m2.id.to_string()],
        )
        .unwrap();
    }

    let work = dir.path().join("work_stale");
    std::fs::create_dir(&work).unwrap();
    let salvaged = salvage_database(&db_path, &work).unwrap();
    let store_out = open_store(&salvaged.path);

    let rows = blob_rows(&salvaged.path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, sha_kept);
    assert_eq!(rows[0].4, 1);
    assert!(store_out.get_attachment_blob(&sha_stale).unwrap().is_none());
    quick_check_store(&store_out).unwrap();
}

#[test]
fn fts5_indexes_blob_backed_textual_attachments_and_excludes_binary_blobs() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("fts_blobs.db");
    let store = open_store(&db_path);
    let conv = Conversation::new("Search blobs");
    store.create_conversation(&conv).unwrap();

    let text_body = b"zephyr quarterly projection needle";
    let text_att = Attachment {
        id: AttachmentId::new(),
        name: "notes.txt".into(),
        mime_type: "text/plain".into(),
        kind: AttachmentKind::File,
        size_bytes: text_body.len() as u64,
        path: None,
        data_base64: Some(encode_base64(text_body)),
        blob_sha256: None,
    };
    let png_att = image_attachment("diagram.png", "image/png", b"BINARY_IMAGE_SECRET_NEEDLE");
    let pdf_att = Attachment {
        id: AttachmentId::new(),
        name: "report.pdf".into(),
        mime_type: "application/pdf".into(),
        kind: AttachmentKind::File,
        size_bytes: 28,
        path: None,
        data_base64: Some(encode_base64(b"%PDF-1.4 SECRET_PDF_NEEDLE")),
        blob_sha256: None,
    };

    let mut msg = Message::user(conv.id, None, "see attached");
    msg.attachments = vec![text_att, png_att, pdf_att];
    store.insert_message(&msg).unwrap();

    // Confirm raw row uses blob_sha256 with no inline data_base64.
    let raw_json = raw_attachments_json(&db_path, msg.id);
    assert!(raw_json.contains("blob_sha256"));
    assert!(!raw_json.contains("data_base64"));

    // Textual attachment body and filenames are indexed.
    assert_eq!(store.search_messages("zephyr", 10).unwrap().0.len(), 1);
    assert_eq!(store.search_messages("notes", 10).unwrap().0.len(), 1);
    assert_eq!(store.search_messages("diagram", 10).unwrap().0.len(), 1);
    assert_eq!(store.search_messages("report", 10).unwrap().0.len(), 1);
    // Binary image and PDF bodies are never indexed.
    assert!(
        store
            .search_messages("BINARY_IMAGE_SECRET_NEEDLE", 10)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(
        store
            .search_messages("SECRET_PDF_NEEDLE", 10)
            .unwrap()
            .0
            .is_empty()
    );

    // Updating the message with a new textual blob refreshes messages_fts.
    let updated_body = b"cobalt revised forecast token";
    msg.attachments[0].data_base64 = Some(encode_base64(updated_body));
    store.update_message(&msg).unwrap();
    assert_eq!(store.search_messages("cobalt", 10).unwrap().0.len(), 1);
    assert!(store.search_messages("zephyr", 10).unwrap().0.is_empty());
    drop(store);

    // Salvage rebuild preserves blob-backed textual FTS5 indexing.
    let work = dir.path().join("work_fts");
    std::fs::create_dir(&work).unwrap();
    let salvaged = salvage_database(&db_path, &work).unwrap();
    let store_out = open_store(&salvaged.path);
    assert_eq!(store_out.search_messages("cobalt", 10).unwrap().0.len(), 1);
    assert!(
        store_out
            .search_messages("BINARY_IMAGE_SECRET_NEEDLE", 10)
            .unwrap()
            .0
            .is_empty()
    );
}
