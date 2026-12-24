//! Startup with databases that are corrupted on purpose (issue 502).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shale_app::cli::{
    DamagedDatabaseError, open_store_accepting_history_loss, open_store_with_recovery,
};
use shale_core::{Conversation, Message, SecretStore};
use shale_store::{MemorySecretStore, Store, checkpoint_store_wal};
use tempfile::TempDir;

const PAGE_SIZE: usize = 4096;

fn secrets() -> Arc<dyn SecretStore> {
    Arc::new(MemorySecretStore::new())
}

/// The primary key index of the settings, which `Store::open` reads.
const SETTINGS_INDEX: &str = "sqlite_autoindex_app_settings_1";

/// A database with 20 conversations and 400 messages in which the root pages of
/// `damaged_objects` are overwritten.
fn damaged_library(damaged_objects: &[&str]) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shale.db");
    let store = Store::open(&path, secrets()).expect("create database");
    for c in 0..20 {
        let conversation = Conversation::new(format!("Chat {c}"));
        store.create_conversation(&conversation).expect("chat");
        let mut parent = None;
        for m in 0..20 {
            let message = Message::user(conversation.id, parent, format!("message {m}"));
            store.insert_message(&message).expect("message");
            parent = Some(message.id);
        }
    }
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);

    let pages: Vec<usize> = damaged_objects
        .iter()
        .map(|object| usize::try_from(root_page(&path, object)).expect("page number"))
        .collect();
    let mut raw = fs::read(&path).expect("read database");
    for page in pages {
        raw[(page - 1) * PAGE_SIZE..page * PAGE_SIZE].fill(0xFF);
    }
    fs::write(&path, raw).expect("write database");
    (dir, path)
}

fn root_page(path: &Path, object: &str) -> i64 {
    rusqlite::Connection::open(path)
        .and_then(|conn| {
            conn.query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                [object],
                |r| r.get(0),
            )
        })
        .expect("root page")
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .expect("list")
        .map(|entry| entry.expect("entry"))
        .filter(|entry| entry.path().is_file())
        .map(|entry| {
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).expect("read file"),
            )
        })
        .collect()
}

fn assert_files_contain(files: &BTreeMap<String, Vec<u8>>, name: &str, expected: &[u8]) {
    assert!(files[name] == expected, "`{name}` must be unchanged");
}

#[test]
fn a_damaged_settings_index_keeps_every_conversation() {
    let (dir, path) = damaged_library(&[SETTINGS_INDEX]);
    let damaged = fs::read(&path).expect("read database");

    let opened = open_store_with_recovery(&path, secrets()).expect("recover");
    let conversations = opened.store.list_conversations().expect("list");
    assert_eq!(conversations.len(), 20);
    for conversation in &conversations {
        let tree = opened.store.load_tree(conversation.id).expect("load");
        assert_eq!(tree.current_active_path().len(), 20);
    }

    let notice = opened.recovery_notice.expect("the user is told");
    assert_eq!(notice.salvage.conversations, 20);
    assert_eq!(notice.salvage.messages, 400);
    let message = notice.notification_message();
    assert!(
        message.contains("20 conversations and 400 messages"),
        "{message}"
    );
    assert!(!message.contains("could not be read"), "{message}");
    assert!(fs::read(&notice.quarantine_path).expect("read quarantined file") == damaged);
    assert!(
        !files_are_left_over(dir.path()),
        "temporary copies must be removed"
    );

    drop(opened.store);
    let reopened = open_store_with_recovery(&path, secrets()).expect("open again");
    assert!(reopened.recovery_notice.is_none());
}

#[test]
fn a_partly_readable_history_is_replaced_only_after_consent() {
    let (dir, path) = damaged_library(&[SETTINGS_INDEX]);
    rusqlite::Connection::open(&path)
        .and_then(|conn| conn.execute("UPDATE messages SET role = 'garbage' WHERE seq = 1", []))
        .expect("damage one message");
    let damaged = fs::read(&path).expect("read database");

    let err = open_store_with_recovery(&path, secrets())
        .err()
        .expect("the user must be asked")
        .downcast::<DamagedDatabaseError>()
        .expect("typed error");
    let report = err.readable_part().expect("most of it is readable");
    assert_eq!((report.conversations, report.messages), (20, 399));
    let question = err.to_string();
    assert!(question.contains("1 of 400 messages"), "{question}");
    assert!(question.contains(&path.display().to_string()), "{question}");
    let unchanged = files(dir.path());
    assert_files_contain(&unchanged, "shale.db", &damaged);
    assert!(unchanged.keys().all(|name| !name.contains(".corrupt.")));

    let opened = open_store_accepting_history_loss(&path, secrets()).expect("continue");
    let notice = opened.recovery_notice.expect("the user is told");
    let message = notice.notification_message();
    assert!(message.contains("1 of 400 messages"), "{message}");
    let report = fs::read_to_string(&notice.report_path).expect("report");
    assert!(report.contains("1 of 400 messages"), "{report}");
    assert_eq!(opened.store.list_conversations().expect("list").len(), 20);
    assert!(fs::read(&notice.quarantine_path).expect("read quarantined file") == damaged);
}

fn files_are_left_over(dir: &Path) -> bool {
    fs::read_dir(dir)
        .expect("list")
        .any(|entry| entry.expect("entry").path().is_dir())
}

#[test]
fn an_unreadable_history_is_replaced_only_after_consent() {
    let (dir, path) = damaged_library(&["messages", SETTINGS_INDEX]);
    let damaged = fs::read(&path).expect("read database");

    for _ in 0..2 {
        let err = open_store_with_recovery(&path, secrets())
            .err()
            .expect("the user must be asked");
        let err = err.downcast::<DamagedDatabaseError>().expect("typed error");
        assert_eq!(err.path, path);
        assert_files_contain(&files(dir.path()), "shale.db", &damaged);
        assert!(
            files(dir.path())
                .keys()
                .all(|name| !name.contains(".corrupt."))
        );
        assert!(!files_are_left_over(dir.path()));
    }

    let opened = open_store_accepting_history_loss(&path, secrets()).expect("start again");
    let notice = opened.recovery_notice.expect("the user is told");
    assert_eq!(notice.salvage.incomplete_tables, ["messages"]);
    assert_eq!(
        opened.store.list_conversations().expect("list").len(),
        20,
        "whatever is readable is kept"
    );
    assert!(fs::read(&notice.quarantine_path).expect("read quarantined file") == damaged);
}

#[test]
fn a_wal_next_to_an_empty_database_file_is_kept() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shale.db");
    let wal = dir.path().join("shale.db-wal");
    fs::write(&path, b"").expect("write database");
    fs::write(&wal, b"transactions").expect("write WAL");

    let err = open_store_with_recovery(&path, secrets())
        .err()
        .expect("the user must be asked");
    assert!(err.is::<DamagedDatabaseError>());
    assert_files_contain(&files(dir.path()), "shale.db-wal", b"transactions");

    let opened = open_store_accepting_history_loss(&path, secrets()).expect("start again");
    let quarantined = opened.recovery_notice.expect("notice").quarantine_path;
    let quarantined_wal = PathBuf::from(format!("{}-wal", quarantined.display()));
    assert_eq!(
        fs::read(quarantined_wal).expect("read quarantined WAL"),
        b"transactions"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_written_keeps_the_damaged_files_in_place() {
    use std::os::unix::fs::PermissionsExt as _;

    let (dir, path) = damaged_library(&[SETTINGS_INDEX]);
    let mut raw = fs::read(&path).expect("read database");
    // An invalid header is handled before `Store::open` resets the folder mode.
    raw[0] = b'X';
    fs::write(&path, &raw).expect("write database");
    let set_mode = |mode| {
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).expect("chmod");
    };
    set_mode(0o500);
    if fs::write(dir.path().join("probe"), b"").is_ok() {
        // Running as root: permissions do not apply.
        set_mode(0o700);
        return;
    }
    let result = open_store_accepting_history_loss(&path, secrets());
    set_mode(0o700);
    let err = result.err().expect("recovery must fail").to_string();
    assert!(
        err.contains("could not be recovered automatically"),
        "{err}"
    );
    assert_files_contain(&files(dir.path()), "shale.db", &raw);
}
