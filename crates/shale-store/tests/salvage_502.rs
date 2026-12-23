//! Salvaging readable rows from databases that are corrupted on purpose (issue 502).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;
use shale_core::{
    Conversation, ConversationId, Folder, Message, MessageId, MessageStatus, ProviderKind,
    TokenUsage,
};
use shale_store::{
    MemorySecretStore, SalvageReport, Store, checkpoint_store_wal, quick_check_store,
    salvage_database,
};
use tempfile::TempDir;

const PAGE_SIZE: usize = 4096;
const CONVERSATIONS: usize = 20;
const MESSAGES_PER_CONVERSATION: usize = 20;

fn open(path: &Path) -> Store {
    Store::open(path, Arc::new(MemorySecretStore::new())).expect("open store")
}

struct Library {
    dir: TempDir,
    path: PathBuf,
    conversations: Vec<ConversationId>,
}

impl Library {
    /// 20 linear conversations with 20 messages each, plus a few user settings.
    fn create() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("shale.db");
        let store = open(&path);
        store.set_setting("theme", "user-theme").expect("setting");
        let folder = Folder {
            id: shale_core::FolderId::new(),
            name: "Work".to_owned(),
            sort_order: 0,
        };
        store.create_folder(&folder).expect("folder");
        let mut conversations = Vec::new();
        for c in 0..CONVERSATIONS {
            let mut conversation = Conversation::new(format!("Chat {c}"));
            conversation.folder_id = Some(folder.id);
            store.create_conversation(&conversation).expect("chat");
            let mut parent: Option<MessageId> = None;
            for m in 0..MESSAGES_PER_CONVERSATION {
                let text = format!("needle{c}x{m}y {}", "text ".repeat(100));
                let message = if m % 2 == 0 {
                    Message::user(conversation.id, parent, text)
                } else {
                    let mut reply = Message::assistant(
                        conversation.id,
                        parent,
                        ProviderKind::OpenAi,
                        "gpt-4.1",
                        text,
                        MessageStatus::Complete,
                    );
                    reply.usage = Some(TokenUsage {
                        input_tokens: 7,
                        output_tokens: 3,
                        ..TokenUsage::default()
                    });
                    reply
                };
                store.insert_message(&message).expect("message");
                parent = Some(message.id);
            }
            conversations.push(conversation.id);
        }
        checkpoint_store_wal(&store).expect("checkpoint");
        drop(store);
        Self {
            dir,
            path,
            conversations,
        }
    }

    fn sql(&self, sql: &str) {
        let conn = Connection::open(&self.path).expect("open raw");
        conn.execute_batch(sql).expect("edit database");
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .expect("checkpoint");
    }

    fn root_page(&self, name: &str) -> usize {
        Connection::open(&self.path)
            .expect("open raw")
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = ?1",
                [name],
                |r| r.get::<_, i64>(0),
            )
            .expect("root page")
            .try_into()
            .expect("page number")
    }

    fn overwrite_page(&self, page: usize) {
        let mut raw = fs::read(&self.path).expect("read database");
        raw[(page - 1) * PAGE_SIZE..page * PAGE_SIZE].fill(0xFF);
        fs::write(&self.path, raw).expect("write database");
    }

    /// Overwrites the leaf page of `messages` that stores `text`.
    fn overwrite_message_page(&self, text: &str) {
        const TABLE_LEAF: u8 = 0x0D;
        let raw = fs::read(&self.path).expect("read database");
        let page = raw
            .chunks(PAGE_SIZE)
            .position(|page| {
                page[0] == TABLE_LEAF
                    && page.windows(text.len()).any(|w| w == text.as_bytes())
                    // The FTS copy of the text has no status next to it.
                    && page.windows(8).any(|w| w == b"\"status\"")
            })
            .expect("page with the message");
        self.overwrite_page(page + 1);
    }

    /// Numbers of the messages on each leaf page of `messages`, counted over all
    /// conversations.
    fn messages_by_page(&self) -> Vec<(usize, Vec<usize>)> {
        const TABLE_LEAF: u8 = 0x0D;
        let raw = fs::read(&self.path).expect("read database");
        let is_message_page = |page: &[u8]| {
            // The FTS copy of the text has no status next to it.
            page[0] == TABLE_LEAF && page.windows(8).any(|w| w == b"\"status\"")
        };
        raw.chunks(PAGE_SIZE)
            .enumerate()
            .filter(|(_, page)| is_message_page(page))
            .map(|(index, page)| {
                let text = String::from_utf8_lossy(page);
                let numbers = text.split("needle").skip(1).filter_map(|rest| {
                    let (number, _) = rest.split_once('y')?;
                    let (c, m) = number.split_once('x')?;
                    let c: usize = c.parse().ok()?;
                    Some(c * MESSAGES_PER_CONVERSATION + m.parse::<usize>().ok()?)
                });
                (index + 1, numbers.collect())
            })
            .collect()
    }

    fn salvage(&self) -> (Store, SalvageReport) {
        let before = self.files();
        let work_dir = self.dir.path().join("work");
        fs::create_dir(&work_dir).expect("work dir");
        let salvaged = salvage_database(&self.path, &work_dir).expect("salvage");
        assert_eq!(self.files(), before, "damaged files must not change");
        let store = open(&salvaged.path);
        quick_check_store(&store).expect("salvaged database is healthy");
        let conn = Connection::open(&salvaged.path).expect("open raw");
        let violations: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                r.get(0)
            })
            .expect("foreign key check");
        assert_eq!(violations, 0);
        (store, salvaged.report)
    }

    fn files(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(self.dir.path())
            .expect("list")
            .map(|entry| entry.expect("entry").path())
            .filter(|path| path.is_file())
            .map(|path| (path.clone(), fs::read(path).expect("read")))
            .collect();
        files.sort();
        files
    }

    fn assert_history_complete(&self, store: &Store) {
        assert_eq!(
            store.list_conversations().expect("list").len(),
            CONVERSATIONS
        );
        for id in &self.conversations {
            let tree = store.load_tree(*id).expect("load conversation");
            assert_eq!(tree.current_active_path().len(), MESSAGES_PER_CONVERSATION);
        }
    }
}

#[test]
fn damaged_settings_index_loses_nothing() {
    let library = Library::create();
    library.overwrite_page(library.root_page("sqlite_autoindex_app_settings_1"));
    assert!(Store::open(&library.path, Arc::new(MemorySecretStore::new())).is_err());

    let (store, report) = library.salvage();
    assert_eq!(report.conversations, 20);
    assert_eq!(report.messages, 400);
    assert_eq!(report.incomplete_tables, Vec::<&str>::new());
    assert!(!report.history_lost());
    library.assert_history_complete(&store);
    assert_eq!(
        store.get_setting("theme").expect("setting").as_deref(),
        Some("user-theme")
    );
    let chat = &store.list_conversations().expect("list")[0];
    assert_eq!(chat.message_count, MESSAGES_PER_CONVERSATION);
    assert!(chat.folder_id.is_some());
    assert_eq!(
        store
            .search_messages("needle3x4y", 10)
            .expect("search")
            .0
            .len(),
        1,
        "the search index is rebuilt"
    );
}

#[test]
fn words_inside_unspaced_text_are_found_after_a_recovery() {
    let library = Library::create();
    let store = open(&library.path);
    let message = Message::user(library.conversations[0], None, "今日は天気がいいです");
    store.insert_message(&message).expect("message");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);
    library.overwrite_page(library.root_page("sqlite_autoindex_app_settings_1"));

    let (store, _) = library.salvage();
    let (found, _) = store.search_messages("天気", 10).expect("search");
    assert_eq!(found.len(), 1);
}

#[test]
fn damaged_message_pages_cost_only_their_own_rows() {
    let library = Library::create();
    library.overwrite_message_page("needle0x0y");
    library.overwrite_message_page("needle9x10y");
    library.overwrite_message_page("needle19x19y");

    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, ["messages"]);
    assert_eq!(report.conversations, 20);
    // Each page holds a handful of rows.
    assert!((370..400).contains(&report.messages), "{report:?}");
    for summary in store.list_conversations().expect("list") {
        let tree = store.load_tree(summary.id).expect("load conversation");
        assert_eq!(
            tree.current_active_path().len(),
            summary.message_count,
            "messages before and after a gap stay on one branch"
        );
    }
}

#[test]
fn readable_messages_between_two_damaged_areas_are_kept() {
    let library = Library::create();
    let is_damaged = |message: &usize| (20..110).contains(message) || (140..370).contains(message);
    let mut readable = 0;
    for (page, messages) in library.messages_by_page() {
        if messages.iter().any(is_damaged) {
            library.overwrite_page(page);
        } else {
            readable += messages.len() as u64;
        }
    }
    // More than the 50 around the damaged areas, so some of the 30 in between.
    assert!((51..=80).contains(&readable), "{readable}");

    let (_store, report) = library.salvage();
    assert_eq!(report.messages, readable);
}

#[test]
fn a_damaged_signature_loses_nothing() {
    let library = Library::create();
    let mut raw = fs::read(&library.path).expect("read database");
    raw[..16].fill(0xFF);
    fs::write(&library.path, raw).expect("write database");

    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, Vec::<&str>::new());
    library.assert_history_complete(&store);
}

#[test]
fn messages_without_their_conversation_get_a_new_one() {
    let library = Library::create();
    library.overwrite_page(library.root_page("conversations"));

    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, ["conversations"]);
    assert_eq!(report.messages, 400);
    library.assert_history_complete(&store);
    assert_eq!(
        store.list_conversations().expect("list")[0].title,
        "Recovered conversation"
    );
}

#[test]
fn unreadable_messages_count_as_lost_history() {
    let library = Library::create();
    library.overwrite_page(library.root_page("messages"));
    let (_store, report) = library.salvage();
    assert_eq!((report.conversations, report.messages), (20, 0));
    assert!(report.history_lost());
}

#[test]
fn a_file_without_any_readable_table_yields_defaults_and_lost_history() {
    let library = Library::create();
    library.overwrite_page(1);
    let (store, report) = library.salvage();
    assert!(report.history_lost());
    assert!(!store.list_presets().expect("presets").is_empty());
    assert!(!store.list_provider_configs().expect("providers").is_empty());
}

#[test]
fn an_intact_but_empty_history_is_not_lost() {
    let library = Library::create();
    library.sql("DELETE FROM conversations; DELETE FROM presets;");
    library.overwrite_page(library.root_page("sqlite_autoindex_app_settings_1"));
    let (store, report) = library.salvage();
    assert!(!report.history_lost());
    assert!(
        store.list_presets().expect("presets").is_empty(),
        "deleted defaults must not come back"
    );
}

#[test]
fn rows_that_shale_cannot_decode_are_left_out() {
    let library = Library::create();
    library.sql(
        "PRAGMA foreign_keys = OFF;
         UPDATE conversations SET id = 'garbage' WHERE title = 'Chat 4';
         UPDATE presets SET data_json = '{' WHERE rowid = (SELECT MIN(rowid) FROM presets);",
    );
    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, ["conversations", "presets"]);
    assert!(store.list_presets().is_ok());
    library.assert_history_complete(&store);
}

#[test]
fn transactions_that_exist_only_in_the_wal_are_recovered() {
    let library = Library::create();
    let writer = Connection::open(&library.path).expect("open raw");
    writer
        .execute(
            "UPDATE conversations SET title = 'Newest title' WHERE title = 'Chat 7'",
            [],
        )
        .expect("write to the WAL");
    // Copy the files as a crash would leave them, while `writer` is still open.
    let crashed = Library {
        dir: tempfile::tempdir().expect("tempdir"),
        path: PathBuf::new(),
        conversations: library.conversations.clone(),
    };
    let crashed = Library {
        path: crashed.dir.path().join("shale.db"),
        ..crashed
    };
    let wal = |path: &Path| PathBuf::from(format!("{}-wal", path.display()));
    fs::copy(&library.path, &crashed.path).expect("copy database");
    fs::copy(wal(&library.path), wal(&crashed.path)).expect("copy WAL");

    let mut raw = fs::read(&crashed.path).expect("read database");
    let page = library.root_page("sqlite_autoindex_app_settings_1");
    raw[(page - 1) * PAGE_SIZE..page * PAGE_SIZE].fill(0xFF);
    fs::write(&crashed.path, raw).expect("write database");
    drop(writer);

    // A failed open must not fold the WAL into the damaged file or delete it.
    let before = fs::read(&crashed.path).expect("read database");
    let wal_before = fs::read(wal(&crashed.path)).expect("read WAL");
    assert!(!wal_before.is_empty());
    assert!(Store::open(&crashed.path, Arc::new(MemorySecretStore::new())).is_err());
    assert!(fs::read(&crashed.path).expect("read database") == before);
    assert!(fs::read(wal(&crashed.path)).expect("read WAL") == wal_before);

    let (store, _) = crashed.salvage();
    assert!(
        store
            .list_conversations()
            .expect("list")
            .iter()
            .any(|chat| chat.title == "Newest title")
    );
}

#[test]
fn a_database_from_before_schema_version_6_keeps_status_and_usage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shale.db");
    let conversation = Conversation::new("Old chat");
    let conn = Connection::open(&path).expect("create old database");
    for migration in shale_store::migrations::MIGRATIONS.iter().take(1) {
        conn.execute_batch(migration.sql).expect("old schema");
    }
    conn.execute(
        "INSERT INTO conversations (id, title, created_at, updated_at) VALUES (?1, 'Old chat', 1, 1)",
        [conversation.id.to_string()],
    )
    .expect("conversation");
    conn.execute(
        "INSERT INTO messages (id, conversation_id, role, content, usage_json, status_json, created_at)
         VALUES (?1, ?2, 'user', 'hello', ?3, '{\"status\":\"cancelled\"}', 1)",
        [
            MessageId::new().to_string(),
            conversation.id.to_string(),
            serde_json::to_string(&TokenUsage {
                input_tokens: 11,
                ..TokenUsage::default()
            })
            .expect("usage"),
        ],
    )
    .expect("message");
    drop(conn);

    let work_dir = dir.path().join("work");
    fs::create_dir(&work_dir).expect("work dir");
    let salvaged = salvage_database(&path, &work_dir).expect("salvage");
    assert_eq!(salvaged.report.incomplete_tables, Vec::<&str>::new());
    let row: (String, i64) = Connection::open(&salvaged.path)
        .expect("open raw")
        .query_row("SELECT status, usage_input_tokens FROM messages", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("message");
    assert_eq!(row, ("cancelled".to_owned(), 11));
    let templates = open(&salvaged.path).list_prompt_templates().expect("list");
    assert!(!templates.is_empty(), "defaults of newer tables are seeded");
}

#[test]
fn an_incomplete_knowledge_index_is_cleared_but_its_folders_stay() {
    let library = Library::create();
    let docs = library.dir.path().join("docs");
    fs::create_dir(&docs).expect("docs");
    fs::write(docs.join("guide.md"), "# Guide\nHow to recover.\n").expect("document");
    let store = open(&library.path);
    let folder = store.add_knowledge_folder("Docs", &docs).expect("folder");
    store.index_knowledge_folder(&folder.id).expect("index");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);
    library.overwrite_page(library.root_page("knowledge_chunks"));

    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, ["knowledge_chunks"]);
    let stats = store.index_knowledge_folder(&folder.id).expect("re-index");
    assert!(stats.chunks_written > 0, "{stats:?}");
}
