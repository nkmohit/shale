//! Regression tests for issues #500 and #501: deleted content must leave the
//! raw database bytes, freed space must return to the filesystem, and the
//! `-wal` file must not keep the size of the largest transaction.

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
            "padding ".repeat(20)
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
    store
        .delete_conversation_returning_usage(secret)
        .expect("delete");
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
        report.purged_fts_indexes, 1,
        "only the message index changed"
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

    let store = open_store(&path);
    insert_kept_chats(&store);
    checkpoint_store_wal(&store).expect("checkpoint");
    assert!(
        marker_occurrences(&path, "TOPSECRETZEBRA") > 0,
        "opening the store must not run the slow compaction"
    );
    assert_eq!(pragma(&path, "auto_vacuum"), 0);

    let report = run_maintenance(&store);
    assert_eq!(report.compaction, CompactionOutcome::Completed);
    assert!(report.wal_truncated);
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
