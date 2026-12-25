//! Regression tests for issues #500 and #501: deleted content must leave the
//! raw database bytes, freed space must return to the filesystem, and the
//! `-wal` file must not keep the size of the largest transaction.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, params};
use shale_core::{Conversation, ConversationId, Message, SecretStore};
use shale_store::migrations::MIGRATIONS;
use shale_store::{
    CompactionOutcome, IntegrityCheckCancel, MaintenanceReport, MemorySecretStore,
    StorageMaintenance, Store, checkpoint_store_wal, quick_check_store,
};
use tempfile::tempdir;

/// Matches the `journal_size_limit` set in `db.rs`.
const WAL_SIZE_LIMIT: u64 = 16 * 1024 * 1024;

fn open_store(path: &Path) -> Arc<Store> {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    Arc::new(Store::open(path, secrets).expect("open store"))
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn wal_size(path: &Path) -> u64 {
    std::fs::metadata(wal_path(path)).map_or(0, |metadata| metadata.len())
}

/// Counts `marker` in the main file and the WAL. ASCII case is ignored because
/// the FTS5 tokenizer stores its terms in lower case.
fn marker_occurrences(path: &Path, marker: &str) -> usize {
    let marker = marker.to_ascii_lowercase();
    [path.to_path_buf(), wal_path(path)]
        .iter()
        .filter_map(|file| std::fs::read(file).ok())
        .map(|bytes| {
            bytes
                .windows(marker.len())
                .filter(|window| window.eq_ignore_ascii_case(marker.as_bytes()))
                .count()
        })
        .sum()
}

fn pragma(path: &Path, name: &str) -> i64 {
    Connection::open(path)
        .and_then(|conn| conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0)))
        .expect("read pragma")
}

fn insert_chat(
    store: &Store,
    title: &str,
    contents: impl Iterator<Item = String>,
) -> ConversationId {
    let conversation = Conversation::new(title);
    store
        .create_conversation(&conversation)
        .expect("create conversation");
    let messages: Vec<Message> = contents
        .map(|content| Message::user(conversation.id, None, content))
        .collect();
    store.insert_messages(&messages).expect("insert messages");
    conversation.id
}

/// Every message has a different secret word, so index terms at all positions
/// within the FTS5 pages are covered.
fn secret_contents() -> impl Iterator<Item = String> {
    (0..200).map(|i| {
        format!(
            "TOPSECRETZEBRA zq{i}xsecretword note {i} {}",
            // Different sizes also leave gaps inside of pages.
            "padding ".repeat(5 + i * 37 % 60)
        )
    })
}

fn insert_kept_chats(store: &Store) {
    for chat in 0..5 {
        insert_chat(
            store,
            &format!("Normal chat {chat}"),
            (0..50).map(|i| format!("ordinary walrus message {i} zebra zone {chat}")),
        );
    }
}

fn assert_kept_chats_intact(store: &Store, path: &Path) {
    quick_check_store(store).expect("database passes quick_check");
    let (hits, _elapsed) = store.search_messages("walrus", 1_000).expect("search");
    assert_eq!(hits.len(), 250, "remaining messages stay searchable");
    Connection::open(path)
        .and_then(|conn| {
            conn.execute_batch(
                "INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');
                 INSERT INTO conversations_fts(conversations_fts) VALUES('integrity-check');
                 INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('integrity-check');",
            )
        })
        .expect("FTS5 indexes pass their integrity check");
}

fn run_maintenance(store: &Arc<Store>) -> MaintenanceReport {
    StorageMaintenance::new()
        .run(&Arc::downgrade(store), &IntegrityCheckCancel::new())
        .expect("maintenance pass")
}

#[test]
fn deleted_conversation_leaves_no_bytes_and_its_space_is_returned() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let store = open_store(&path);
    assert_eq!(
        pragma(&path, "auto_vacuum"),
        2,
        "new databases are incremental"
    );

    insert_kept_chats(&store);
    let secret = insert_chat(&store, "TOPSECRETZEBRA title", secret_contents());
    checkpoint_store_wal(&store).expect("checkpoint");
    assert!(marker_occurrences(&path, "TOPSECRETZEBRA") > 0);
    assert!(marker_occurrences(&path, "xsecretword") > 0);
    let size_before = std::fs::metadata(&path).expect("metadata").len();

    assert!(store.delete_conversation(secret).expect("delete"));
    checkpoint_store_wal(&store).expect("checkpoint");
    // The checkpoint alone, as run at shutdown, is enough to purge the text of
    // the messages. Only lower-case index terms may remain until maintenance.
    let bytes = std::fs::read(&path).expect("read database");
    assert!(
        !bytes
            .windows("TOPSECRETZEBRA".len())
            .any(|window| window == b"TOPSECRETZEBRA")
    );
    let free_before = pragma(&path, "freelist_count");
    assert!(free_before > 0);

    let report = run_maintenance(&store);
    assert_eq!(report.compaction, CompactionOutcome::NotNeeded);
    assert!(report.released_pages > 0);
    assert!(report.deleted_data_is_gone(), "{report:?}");
    assert!(report.wal_truncated);
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    assert_eq!(pragma(&path, "freelist_count"), 0);
    assert!(std::fs::metadata(&path).expect("metadata").len() < size_before);
    assert_kept_chats_intact(&store, &path);
}

#[test]
fn maintenance_purges_a_delete_without_waiting_for_shutdown() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let store = open_store(&path);
    insert_kept_chats(&store);
    let secret = insert_chat(&store, "Secret", secret_contents());
    store.delete_conversation(secret).expect("delete");
    assert!(
        marker_occurrences(&path, "TOPSECRETZEBRA") > 0,
        "the WAL still holds the text before maintenance"
    );

    assert!(run_maintenance(&store).wal_truncated);
    assert_eq!(wal_size(&path), 0);
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    assert_kept_chats_intact(&store, &path);
}

#[test]
fn purge_left_over_from_a_closed_session_and_edits_are_handled() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let conversation = Conversation::new("Kept chat");
    let mut message = Message::user(conversation.id, None, "original xsecretword text");
    {
        let store = open_store(&path);
        insert_kept_chats(&store);
        run_maintenance(&store);
        store
            .create_conversation(&conversation)
            .expect("create conversation");
        store.insert_message(&message).expect("insert message");
        let secret = insert_chat(&store, "Secret", secret_contents());
        store.delete_conversation(secret).expect("delete");
        message.content = "replacement".to_owned();
        store.update_message(&message).expect("edit message");
        checkpoint_store_wal(&store).expect("checkpoint");
    }

    let store = open_store(&path);
    let report = run_maintenance(&store);
    assert_eq!(
        report.purged_fts_indexes, 2,
        "message and conversation title indexes changed, not knowledge"
    );
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    assert_kept_chats_intact(&store, &path);
    assert_eq!(run_maintenance(&store).purged_fts_indexes, 0);
}

/// Builds a schema V8 database the way earlier releases did: no auto-vacuum, no
/// secure delete, and a secret chat that was deleted before the upgrade.
fn create_v8_database_with_deleted_secret(path: &Path) {
    let conn = Connection::open(path).expect("create legacy database");
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA secure_delete = OFF;
         PRAGMA foreign_keys = ON;
         CREATE TABLE schema_migrations (
             version INTEGER PRIMARY KEY NOT NULL, name TEXT NOT NULL, applied_at INTEGER NOT NULL
         );",
    )
    .expect("legacy pragmas");
    for migration in MIGRATIONS.iter().filter(|migration| migration.version <= 8) {
        conn.execute_batch(migration.sql).expect("apply migration");
        conn.execute(
            "INSERT INTO schema_migrations VALUES (?1, ?2, 0)",
            params![migration.version, migration.name],
        )
        .expect("record migration");
    }
    conn.execute_batch(
        "INSERT INTO conversations (id, title, created_at, updated_at) VALUES ('secret', 'Secret', 0, 0);",
    )
    .expect("insert conversation");
    for (i, content) in secret_contents().enumerate() {
        conn.execute(
            "INSERT INTO messages (id, conversation_id, role, content, status_json, created_at)
             VALUES (?1, 'secret', 'user', ?2, '{\"status\":\"complete\"}', 0)",
            params![format!("secret-{i}"), content],
        )
        .expect("insert message");
    }
    conn.execute("DELETE FROM conversations WHERE id = 'secret'", [])
        .expect("delete conversation");
}

#[test]
fn upgraded_database_is_compacted_once_and_loses_old_remnants() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    create_v8_database_with_deleted_secret(&path);
    assert_eq!(pragma(&path, "auto_vacuum"), 0);
    assert!(
        marker_occurrences(&path, "TOPSECRETZEBRA") > 0,
        "legacy v8 database must contain deleted remnants before upgrade"
    );

    let store = open_store(&path);
    insert_kept_chats(&store);
    checkpoint_store_wal(&store).expect("checkpoint");
    // Migration v26 recreates FTS5 tables and may overwrite freed pages from the v8 delete,
    // so verify auto_vacuum stayed 0 (compaction was deferred to background maintenance).
    assert_eq!(
        pragma(&path, "auto_vacuum"),
        0,
        "opening the store must not run the slow compaction"
    );

    let report = run_maintenance(&store);
    assert_eq!(report.compaction, CompactionOutcome::Completed);
    assert!(report.wal_truncated);
    assert!(report.deleted_data_is_gone(), "{report:?}");
    assert_eq!(pragma(&path, "auto_vacuum"), 2);
    assert_eq!(pragma(&path, "freelist_count"), 0);
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    assert_kept_chats_intact(&store, &path);

    assert_eq!(
        run_maintenance(&store).compaction,
        CompactionOutcome::NotNeeded,
        "compaction runs only once per database"
    );
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).expect("metadata").len()
}

fn expected_file_size(path: &Path) -> u64 {
    u64::try_from(pragma(path, "page_count") * pragma(path, "page_size")).expect("file size")
}

/// Reads through every connection of the read pool, so that each of them has
/// the database file mapped into memory.
fn map_file_in_every_reader(store: &Store) {
    for _ in 0..store.read_pool_size() * 2 {
        store.search_messages("walrus", 1_000).expect("search");
        store.list_conversations().expect("list conversations");
    }
}

/// Windows cannot shorten a file while a connection has it mapped, and SQLite
/// ignores that error, so deleted text would stay after the last page.
#[test]
fn file_is_shortened_although_open_connections_had_it_mapped() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let store = open_store(&path);
    insert_kept_chats(&store);
    let secret = insert_chat(&store, "TOPSECRETZEBRA title", secret_contents());
    checkpoint_store_wal(&store).expect("checkpoint");
    map_file_in_every_reader(&store);
    let size_before = file_size(&path);

    assert!(store.delete_conversation(secret).expect("delete"));
    let report = run_maintenance(&store);

    assert!(report.deleted_data_is_gone(), "{report:?}");
    assert!(file_size(&path) < size_before);
    assert_eq!(file_size(&path), expected_file_size(&path));
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    assert_kept_chats_intact(&store, &path);
}

/// The end that an earlier session could not cut off has to go at the next
/// start, even if nothing was written since.
#[test]
fn text_left_after_the_last_page_is_removed_at_the_next_start() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    {
        let store = open_store(&path);
        insert_kept_chats(&store);
        assert!(run_maintenance(&store).deleted_data_is_gone());
    }
    let clean_size = file_size(&path);
    let mut bytes = std::fs::read(&path).expect("read database");
    let page_size = usize::try_from(pragma(&path, "page_size")).expect("page size");
    bytes.extend(b"TOPSECRETZEBRA  ".iter().cycle().take(3 * page_size));
    std::fs::write(&path, bytes).expect("append leftover pages");

    let store = open_store(&path);
    map_file_in_every_reader(&store);
    assert!(marker_occurrences(&path, "TOPSECRETZEBRA") > 0);
    let report = run_maintenance(&store);

    assert!(report.deleted_data_is_gone(), "{report:?}");
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(file_size(&path), clean_size);
    assert_kept_chats_intact(&store, &path);
}

/// A connection outside the store stands for a second process, whose mapping
/// cannot be switched off. The report must match what is really in the file.
#[test]
fn report_is_truthful_while_another_process_has_the_file_mapped() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let store = open_store(&path);
    insert_kept_chats(&store);
    let secret = insert_chat(&store, "Secret", secret_contents());
    checkpoint_store_wal(&store).expect("checkpoint");
    let other_process = Connection::open(&path).expect("open second connection");
    other_process
        .execute_batch("PRAGMA mmap_size = 268435456;")
        .expect("enable mapping");
    let _: i64 = other_process
        .query_row("SELECT SUM(LENGTH(content)) FROM messages", [], |row| {
            row.get(0)
        })
        .expect("map the file");

    store.delete_conversation(secret).expect("delete");
    let report = run_maintenance(&store);
    let excess = file_size(&path) - expected_file_size(&path);
    let remaining = report.remaining.expect("files were checked");
    assert_eq!(remaining.excess_bytes, excess);
    assert_eq!(report.deleted_data_is_gone(), excess == 0);
    if cfg!(windows) {
        assert!(excess > 0, "Windows cannot shorten a mapped file");
    }

    drop(other_process);
    let report = run_maintenance(&store);
    assert!(report.deleted_data_is_gone(), "{report:?}");
    assert_eq!(file_size(&path), expected_file_size(&path));
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_kept_chats_intact(&store, &path);
}

#[test]
fn removed_knowledge_folder_leaves_no_index_bytes() {
    let dir = tempdir().expect("create tempdir");
    let docs = dir.path().join("docs");
    std::fs::create_dir(&docs).expect("create docs");
    for (i, content) in secret_contents().enumerate() {
        std::fs::write(docs.join(format!("note{i}.md")), content).expect("write note");
    }
    let path = dir.path().join("db").join("shale.db");
    let store = open_store(&path);
    let folder = store
        .add_knowledge_folder("Docs", &docs)
        .expect("add folder");
    store
        .index_knowledge_folder(&folder.id)
        .expect("index folder");
    checkpoint_store_wal(&store).expect("checkpoint");
    assert!(marker_occurrences(&path, "xsecretword") > 0);

    store
        .remove_knowledge_folder(&folder.id)
        .expect("remove folder");
    run_maintenance(&store);
    assert_eq!(marker_occurrences(&path, "TOPSECRETZEBRA"), 0);
    assert_eq!(marker_occurrences(&path, "xsecretword"), 0);
    quick_check_store(&store).expect("database passes quick_check");
}

#[test]
fn wal_shrinks_after_a_large_transaction() {
    let dir = tempdir().expect("create tempdir");
    let path = dir.path().join("shale.db");
    let store = open_store(&path);
    let filler = "lorem ipsum ".repeat(700);
    insert_chat(
        &store,
        "Import",
        (0..3_000).map(|i| format!("{i} {filler}")),
    );
    assert!(
        wal_size(&path) > WAL_SIZE_LIMIT,
        "the test must exceed the limit to be meaningful"
    );

    for i in 0..5 {
        store
            .set_setting("test.small_commit", &i.to_string())
            .expect("small commit");
    }
    assert!(
        wal_size(&path) <= WAL_SIZE_LIMIT,
        "WAL is still {} bytes",
        wal_size(&path)
    );

    assert!(run_maintenance(&store).wal_truncated);
    assert_eq!(wal_size(&path), 0);
}

#[test]
fn cancelled_or_in_memory_maintenance_does_nothing() {
    let dir = tempdir().expect("create tempdir");
    let store = open_store(&dir.path().join("shale.db"));
    let cancel = IntegrityCheckCancel::new();
    cancel.cancel();
    let mut maintenance = StorageMaintenance::new();
    let report = maintenance
        .run(&Arc::downgrade(&store), &cancel)
        .expect("cancelled pass");
    assert_eq!(report, MaintenanceReport::default());

    let in_memory = open_store(Path::new(":memory:"));
    assert_eq!(run_maintenance(&in_memory), MaintenanceReport::default());
}
