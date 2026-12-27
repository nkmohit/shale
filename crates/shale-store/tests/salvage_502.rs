//! Salvaging readable rows from databases that are corrupted on purpose (issue 502).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;
use shale_core::{
    ArenaColumn, ArenaSession, Conversation, ConversationId, Folder, Message, MessageId,
    MessageStatus, ModelParams, ProviderKind, RatedReply, ReplyRating, Thumb, TokenUsage,
    UsageRecord, UsageSource,
};
use shale_store::{
    MemorySecretStore, MissingRows, SalvageReport, Store, StoreError, checkpoint_store_wal,
    quick_check_store, salvage_database,
};
use tempfile::TempDir;

const PAGE_SIZE: usize = 4096;
const CONVERSATIONS: usize = 20;
const MESSAGES_PER_CONVERSATION: usize = 20;

fn open(path: &Path) -> Store {
    Store::open(path, Arc::new(MemorySecretStore::new())).expect("open store")
}

const MESSAGES: usize = CONVERSATIONS * MESSAGES_PER_CONVERSATION;
const NOTHING_MISSING: MissingRows = MissingRows {
    known: 0,
    maybe_more: false,
};

fn missing(rows: usize) -> MissingRows {
    MissingRows {
        known: rows as u64,
        maybe_more: false,
    }
}

/// Where one row is stored on a leaf page of a table.
struct Cell {
    rowid: usize,
    /// Position of the rowid in the file.
    rowid_at: usize,
    payload_at: usize,
    payload_len: usize,
}

/// A leaf page of a table and its rows.
struct Leaf {
    page: usize,
    cells: Vec<Cell>,
}

impl Leaf {
    fn rowids(&self) -> BTreeSet<usize> {
        self.cells.iter().map(|cell| cell.rowid).collect()
    }
}

/// Reads a big-endian number of 2 or 4 bytes.
fn number(raw: &[u8], at: usize, len: usize) -> usize {
    raw[at..at + len]
        .iter()
        .fold(0, |number, byte| (number << 8) | usize::from(*byte))
}

/// Reads a variable-length integer below 2^56 and returns the position after it.
fn varint(raw: &[u8], mut at: usize) -> (usize, usize) {
    let mut value = 0;
    loop {
        value = (value << 7) | usize::from(raw[at] & 0x7F);
        at += 1;
        if raw[at - 1] & 0x80 == 0 {
            return (value, at);
        }
    }
}

/// Collects the leaf pages below `page` of a table in rowid order.
fn collect_leaves(raw: &[u8], page: usize, leaves: &mut Vec<Leaf>) {
    const TABLE_LEAF: u8 = 0x0D;
    let start = (page - 1) * PAGE_SIZE;
    let is_leaf = raw[start] == TABLE_LEAF;
    let cell_pointers = start + if is_leaf { 8 } else { 12 };
    let cells =
        (0..number(raw, start + 3, 2)).map(|n| start + number(raw, cell_pointers + 2 * n, 2));
    if is_leaf {
        let cells = cells
            .map(|cell| {
                let (payload_len, rowid_at) = varint(raw, cell);
                let (rowid, payload_at) = varint(raw, rowid_at);
                Cell {
                    rowid,
                    rowid_at,
                    payload_at,
                    payload_len,
                }
            })
            .collect();
        leaves.push(Leaf { page, cells });
    } else {
        for cell in cells {
            collect_leaves(raw, number(raw, cell, 4), leaves);
        }
        collect_leaves(raw, number(raw, start + 8, 4), leaves);
    }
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
            parent_id: None,
            instructions: None,
            default_preset_id: None,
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

    fn edit(&self, edit: impl FnOnce(&mut Vec<u8>)) {
        let mut raw = fs::read(&self.path).expect("read database");
        edit(&mut raw);
        fs::write(&self.path, raw).expect("write database");
    }

    /// Leaf pages of `messages`. The rowid of a message is its number plus one.
    fn message_leaves(&self) -> Vec<Leaf> {
        let raw = fs::read(&self.path).expect("read database");
        let mut leaves = Vec::new();
        collect_leaves(&raw, self.root_page("messages"), &mut leaves);
        assert!(leaves.len() > 20, "the messages fill many pages");
        leaves
    }

    /// Salvages and checks that exactly the messages with the rowids `lost` are
    /// missing, by their text, and that the report says so.
    fn assert_only_lost(&self, lost: &BTreeSet<usize>) -> (Store, SalvageReport) {
        let (store, report) = self.salvage();
        let found: BTreeSet<String> = Connection::open(self.dir.path().join("work/salvaged.db"))
            .expect("open raw")
            .prepare("SELECT substr(content, 1, instr(content, ' ') - 1) FROM messages")
            .expect("query")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("texts");
        let expected: BTreeSet<String> = (1..=MESSAGES)
            .filter(|rowid| !lost.contains(rowid))
            .map(|rowid| {
                let c = (rowid - 1) / MESSAGES_PER_CONVERSATION;
                let m = (rowid - 1) % MESSAGES_PER_CONVERSATION;
                format!("needle{c}x{m}y")
            })
            .collect();
        assert_eq!(found, expected);
        assert_eq!(report.messages, expected.len() as u64);
        assert_eq!(report.missing_messages.known, lost.len() as u64);
        assert_eq!(report.missing_conversations, NOTHING_MISSING);
        (store, report)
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
fn a_damaged_message_page_costs_exactly_its_own_rows() {
    let page_count = Library::create().message_leaves().len();
    for damaged in [0, page_count / 2, page_count - 1] {
        let library = Library::create();
        let leaf = &library.message_leaves()[damaged];
        library.overwrite_page(leaf.page);
        let (_, report) = library.assert_only_lost(&leaf.rowids());
        assert!(!report.missing_messages.maybe_more, "page {damaged}");
        assert!(!report.history_complete() && !report.history_lost());
    }
}

#[test]
fn a_damaged_rowid_loses_nothing() {
    let library = Library::create();
    let leaves = library.message_leaves();
    let cell = &leaves[leaves.len() / 2].cells[2];
    // The next rows of the table then look as if they were out of order.
    library.edit(|raw| {
        raw[cell.rowid_at] ^= 0x20;
        assert!(varint(raw, cell.rowid_at).0 > MESSAGES);
    });
    let (store, report) = library.assert_only_lost(&BTreeSet::new());
    assert!(report.history_complete(), "{report:?}");
    library.assert_history_complete(&store);
}

#[test]
fn a_damaged_rowid_before_a_damaged_page_does_not_hide_the_rows_after_it() {
    let library = Library::create();
    let leaves = library.message_leaves();
    let middle = leaves.len() / 2;
    let cell = leaves[middle].cells.last().expect("cell");
    library.edit(|raw| raw[cell.rowid_at] ^= 0x20);
    library.overwrite_page(leaves[middle + 1].page);
    library.overwrite_page(leaves[middle + 4].page);
    let mut lost = leaves[middle + 1].rowids();
    lost.append(&mut leaves[middle + 4].rowids());
    library.assert_only_lost(&lost);
}

#[test]
fn a_page_overwritten_by_a_later_one_costs_only_its_own_rows() {
    let library = Library::create();
    let leaves = library.message_leaves();
    let overwritten = &leaves[leaves.len() / 4];
    let source = (leaves[leaves.len() - 2].page - 1) * PAGE_SIZE;
    library.edit(|raw| {
        raw.copy_within(
            source..source + PAGE_SIZE,
            (overwritten.page - 1) * PAGE_SIZE,
        );
    });
    let (_, report) = library.assert_only_lost(&overwritten.rowids());
    assert!(!report.missing_messages.maybe_more);
}

#[test]
fn messages_that_disappear_without_an_error_are_counted() {
    let library = Library::create();
    let leaves = library.message_leaves();
    let leaf = &leaves[leaves.len() / 2];
    let cell_count_at = (leaf.page - 1) * PAGE_SIZE + 4;
    library.edit(|raw| raw[cell_count_at] -= 3);
    let lost = leaf.cells.iter().rev().take(3).map(|cell| cell.rowid);
    let (_, report) = library.assert_only_lost(&lost.collect());
    assert_eq!(report.incomplete_tables, ["messages"]);
}

#[test]
fn a_damaged_overflow_page_costs_only_its_own_message() {
    let library = Library::create();
    // Long enough for several overflow pages.
    library.sql(
        "DROP TRIGGER messages_fts_update;
         UPDATE messages SET content = content || printf('%.*c', 20000, 'x') WHERE seq = 200;",
    );
    let leaves = library.message_leaves();
    let cell = leaves
        .iter()
        .flat_map(|leaf| &leaf.cells)
        .find(|cell| cell.rowid == 200)
        .expect("long message");
    // Part of the row on the leaf page, as the SQLite file format defines it. The
    // number of the first overflow page follows.
    let smallest = (PAGE_SIZE - 12) * 32 / 255 - 23;
    let fitting = smallest + (cell.payload_len - smallest) % (PAGE_SIZE - 4);
    let local = if fitting <= PAGE_SIZE - 35 {
        fitting
    } else {
        smallest
    };
    let raw = fs::read(&library.path).expect("read database");
    library.overwrite_page(number(&raw, cell.payload_at + local, 4));
    let (_, report) = library.assert_only_lost(&BTreeSet::from([200]));
    assert!(!report.missing_messages.maybe_more);
}

#[test]
fn a_damaged_message_index_loses_nothing() {
    let library = Library::create();
    library.overwrite_page(library.root_page("sqlite_autoindex_messages_1"));
    library.overwrite_page(library.root_page("idx_messages_conversation"));
    let (_, report) = library.assert_only_lost(&BTreeSet::new());
    assert!(report.history_complete(), "{report:?}");
}

#[test]
fn missing_messages_are_counted_without_the_message_index() {
    let library = Library::create();
    let leaves = library.message_leaves();
    let leaf = &leaves[leaves.len() / 2];
    library.overwrite_page(leaf.page);
    for index in [
        "sqlite_autoindex_messages_1",
        "idx_messages_conversation",
        "idx_messages_parent",
    ] {
        library.overwrite_page(library.root_page(index));
    }
    let (_, report) = library.assert_only_lost(&leaf.rowids());
    assert!(
        !report.missing_messages.maybe_more,
        "the conversations store how many messages they have"
    );

    // Without the conversations, nothing proves that the count is complete.
    library.overwrite_page(library.root_page("conversations"));
    fs::remove_dir_all(library.dir.path().join("work")).expect("remove work dir");
    let (_, report) = library.salvage();
    assert!(report.missing_messages.maybe_more);
    assert_eq!(report.missing_messages.known, leaf.cells.len() as u64);
}

#[test]
fn a_database_from_a_newer_version_is_not_salvaged() {
    let library = Library::create();
    library.sql("INSERT INTO schema_migrations (version, name, applied_at) VALUES (999, 'x', 0);");
    let work_dir = library.dir.path().join("work");
    fs::create_dir(&work_dir).expect("work dir");
    let err = salvage_database(&library.path, &work_dir).expect_err("must refuse");
    assert!(
        matches!(err, StoreError::SchemaTooNew { found: 999, .. }),
        "{err}"
    );
}

#[test]
fn a_wal_that_holds_the_whole_database_is_read_next_to_an_empty_file() {
    let library = Library::create();
    let writer = Connection::open(&library.path).expect("open raw");
    writer
        .execute_batch("PRAGMA wal_autocheckpoint = 0; VACUUM;")
        .expect("write every page to the WAL");
    let wal = |path: &Path| PathBuf::from(format!("{}-wal", path.display()));
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shale.db");
    fs::write(&path, b"").expect("empty database");
    fs::copy(wal(&library.path), wal(&path)).expect("copy WAL");
    drop(writer);

    let crashed = Library {
        dir,
        path,
        conversations: library.conversations,
    };
    let (store, report) = crashed.salvage();
    assert!(report.history_complete(), "{report:?}");
    crashed.assert_history_complete(&store);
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
    assert_eq!(report.missing_conversations, missing(20));
    assert_eq!(report.missing_messages, NOTHING_MISSING);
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
    assert_eq!(report.missing_messages, missing(400));
    assert!(report.history_lost());
}

#[test]
fn a_file_without_any_readable_table_yields_defaults_and_lost_history() {
    let library = Library::create();
    library.overwrite_page(1);
    let (store, report) = library.salvage();
    assert!(report.history_lost());
    assert!(report.missing_messages.maybe_more);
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
        .create_scalar_function(
            "shale_fts_text",
            1,
            rusqlite::functions::FunctionFlags::SQLITE_UTF8
                | rusqlite::functions::FunctionFlags::SQLITE_INNOCUOUS,
            |ctx| ctx.get::<String>(0),
        )
        .expect("register shale_fts_text");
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

fn total_cost_and_requests(store: &Store) -> (f64, u64, u64) {
    let summary = store.compute_cost_summary().expect("cost summary");
    let input = summary.total_usage.input_tokens;
    (summary.total_cost_usd, summary.total_requests, input)
}

fn save_arena_session(store: &Store) -> ArenaSession {
    let mut column = ArenaColumn::new(ProviderKind::OpenAi, "gpt-4.1", ModelParams::default());
    column.usage = Some(TokenUsage {
        input_tokens: 1_000,
        ..TokenUsage::default()
    });
    column.cost_usd = Some(0.5);
    let session = ArenaSession::new("Compare", vec![column]).expect("session");
    store.save_arena_session(&session).expect("arena session");
    session
}

/// The migration that creates the ledger runs on the new, empty database, so the ledger
/// of an older database must be filled from the copied rows.
#[test]
fn a_database_from_before_the_usage_ledger_keeps_its_spend() {
    let library = Library::create();
    let store = open(&library.path);
    save_arena_session(&store);
    let before = total_cost_and_requests(&store);
    assert_eq!(before.1, MESSAGES as u64 / 2 + 1);
    drop(store);
    library.sql(
        "DROP TABLE usage_ledger;
         ALTER TABLE messages DROP COLUMN usage_ledger_id;
         ALTER TABLE arena_sessions DROP COLUMN usage_ledger_ids_json;
         DELETE FROM schema_migrations WHERE version >= 10;",
    );
    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, Vec::<&str>::new());
    assert_eq!(total_cost_and_requests(&store), before);
}

/// The number of a lost ledger row must not be given to another request while an old
/// message or Arena session still points to it.
#[test]
fn lost_ledger_rows_are_restored_and_never_shared() {
    let library = Library::create();
    let store = open(&library.path);
    let session = save_arena_session(&store);
    let before = total_cost_and_requests(&store);
    drop(store);
    library.sql("DELETE FROM usage_ledger WHERE id = 1 OR source = 'arena';");
    let (store, _) = library.salvage();
    let restored = total_cost_and_requests(&store);
    assert_eq!(restored.1, before.1 - 1, "only the Arena row is gone");

    store
        .record_usage(&UsageRecord {
            source: UsageSource::Title,
            provider_kind: ProviderKind::OpenAi,
            model_id: "gpt-4.1".to_owned(),
            occurred_at: chrono::Utc::now(),
            usage: TokenUsage {
                input_tokens: 5,
                ..TokenUsage::default()
            },
            generated_images: 0,
            cost_usd: Some(0.25),
            pricing: None,
        })
        .expect("new usage");
    // Saving the old session again adds its own row instead of changing the new one.
    store.save_arena_session(&session).expect("arena session");
    let after = total_cost_and_requests(&store);
    assert_eq!(after.1, before.1 + 1);
    assert!(
        (after.0 - before.0 - 0.25).abs() < 1e-9,
        "{after:?} {before:?}"
    );
}

/// Ratings come along, except those of a reply that was lost.
#[test]
fn ratings_are_kept_with_their_replies() {
    let library = Library::create();
    let store = open(&library.path);
    let session = save_arena_session(&store);
    let conversation_id = library.conversations[0];
    let replies: Vec<MessageId> = store
        .load_tree(conversation_id)
        .expect("tree")
        .current_active_path()
        .iter()
        .filter(|message| message.can_be_rated())
        .map(|message| message.id)
        .collect();
    let rating = ReplyRating::new(Thumb::Down, Some("Too long"));
    for &message_id in &replies[..2] {
        let reply = RatedReply::Message {
            conversation_id,
            message_id,
        };
        store.set_reply_rating(reply, Some(&rating)).expect("rate");
    }
    drop(store);
    library.sql(&format!(
        "PRAGMA foreign_keys = OFF;
         DELETE FROM messages WHERE id = '{}';
         INSERT INTO reply_ratings (arena_session_id, arena_column, provider_id, model_id,
             replied_at, rating)
         VALUES ('{}', 0, 'open_ai', 'gpt-4.1', 1, 1);",
        replies[1], session.id
    ));

    let (store, _) = library.salvage();
    let tree = store.load_tree(conversation_id).expect("tree");
    assert_eq!(tree.rating(replies[0]), Some(&rating));
    assert_eq!(tree.rating(replies[1]), None);
    let session = store.load_arena_session(session.id).expect("session");
    assert_eq!(session.ratings.len(), 1);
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
    let indexed = store.list_knowledge_folders().expect("folders");
    assert!(indexed[0].index_report.is_some());
    // A lost choice would let the chat search a folder that the user turned off for it.
    let chat = store.list_conversations().expect("list")[0].id;
    store
        .set_conversation_knowledge_folder(chat, &folder.id, Some(false))
        .expect("choice");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);
    library.overwrite_page(library.root_page("knowledge_chunks"));

    let (store, report) = library.salvage();
    assert_eq!(report.incomplete_tables, ["knowledge_chunks"]);
    let folders = store.list_knowledge_folders().expect("folders");
    assert_eq!(folders.len(), 1);
    assert_eq!(
        folders[0].index_report, None,
        "the emptied index has no report"
    );
    let choices = store
        .list_conversation_knowledge_overrides()
        .expect("choices");
    assert_eq!(choices.len(), 1);
    assert!(choices[0].conversation_id == chat && !choices[0].enabled);
    let stats = store.index_knowledge_folder(&folder.id).expect("re-index");
    assert!(stats.chunks_written > 0, "{stats:?}");
}

#[test]
fn a_damaged_index_report_does_not_block_the_folder_list() {
    let library = Library::create();
    let store = open(&library.path);
    for name in ["Docs", "Notes"] {
        let path = library.dir.path().join(name);
        fs::create_dir(&path).expect("directory");
        store.add_knowledge_folder(name, &path).expect("folder");
    }
    drop(store);
    library.sql("UPDATE knowledge_folders SET index_report_json = x'ff' WHERE name = 'Docs';");

    let (store, report) = library.salvage();
    assert!(report.incomplete_tables.contains(&"knowledge_folders"));
    let folders = store.list_knowledge_folders().expect("folder list");
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0].name, "Notes");
}

#[test]
fn request_snapshots_are_kept_only_for_matching_messages() {
    use chrono::Utc;
    use shale_core::{
        MessageRequestSnapshot, ModelParams, ProviderKind, RequestMessageSnapshot,
        RequestRoundSnapshot, Role,
    };

    let library = Library::create();
    let store = open(&library.path);
    let conv_a = library.conversations[0];
    let conv_b = library.conversations[1];
    let replies_a: Vec<MessageId> = store
        .load_tree(conv_a)
        .expect("tree a")
        .current_active_path()
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.id)
        .collect();
    let replies_b: Vec<MessageId> = store
        .load_tree(conv_b)
        .expect("tree b")
        .current_active_path()
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.id)
        .collect();
    let make_snap = || MessageRequestSnapshot {
        provider: ProviderKind::OpenAi,
        model: "gpt-4.1".into(),
        params: ModelParams::default(),
        system_prompt: Some("sys".into()),
        native_web_search: false,
        supports_vision: false,
        image_output: None,
        discovered_max_output_tokens: None,
        num_ctx: None,
        tools_rejected: false,
        captured_at: Utc::now(),
        rounds: vec![RequestRoundSnapshot {
            round_index: 0,
            messages: vec![RequestMessageSnapshot {
                role: Role::User,
                content: "hello".into(),
                reasoning: None,
                attachments: Vec::new(),
                tool_calls: Vec::new(),
                truncated: false,
            }],
            omitted_messages: 0,
            tools: Vec::new(),
            omitted_tools: 0,
            replay_state_entries: 0,
            truncated: false,
        }],
        omitted_rounds: 0,
        truncated: false,
    };

    store
        .save_message_request_snapshot(replies_a[0], conv_a, &make_snap())
        .expect("save valid");
    store
        .save_message_request_snapshot(replies_b[0], conv_b, &make_snap())
        .expect("save mismatched");
    drop(store);

    // Corrupt conversation_id on the second snapshot and insert an orphan snapshot.
    library.sql(&format!(
        "PRAGMA foreign_keys = OFF;
         UPDATE message_request_snapshots SET conversation_id = '{conv_a}' WHERE message_id = '{}';
         INSERT INTO message_request_snapshots (message_id, conversation_id, payload_json, payload_bytes, captured_at)
         VALUES ('00000000-0000-4000-8000-00000000dead', '{conv_a}', '{{}}', 2, 1);",
        replies_b[0]
    ));

    let (store, report) = library.salvage();
    assert!(
        report.incomplete_tables.is_empty(),
        "unexpected incomplete_tables: {:?}",
        report.incomplete_tables
    );
    assert!(
        store
            .get_message_request_snapshot(conv_a, replies_a[0])
            .expect("load valid")
            .is_some()
    );
    assert_eq!(
        store
            .get_message_request_snapshot(conv_a, replies_b[0])
            .expect("load mismatched"),
        None
    );
    assert_eq!(
        store
            .get_message_request_snapshot(conv_b, replies_b[0])
            .expect("load mismatched under b"),
        None
    );
}

#[test]
fn damaged_or_empty_conversation_tags_recovers_surviving_tags_json() {
    // (a1) Physically damaged `conversation_tags` B-tree while `conversations.tags_json` survives.
    let library = Library::create();
    let store = open(&library.path);
    let conv_a = library.conversations[0];
    let conv_b = library.conversations[1];
    store
        .set_conversation_tags(conv_a, &["rust".into(), "work".into()])
        .expect("set tags a");
    store
        .set_conversation_tags(conv_b, &["rust".into()])
        .expect("set tags b");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);

    library.overwrite_page(library.root_page("conversation_tags"));
    let (store, report) = library.salvage();
    assert!(
        report.incomplete_tables.contains(&"conversation_tags"),
        "expected conversation_tags in incomplete_tables: {:?}",
        report.incomplete_tables
    );
    assert_eq!(
        store.get_conversation(conv_a).expect("conv a").tags,
        vec!["rust", "work"]
    );
    assert_eq!(
        store.get_conversation_summary(conv_a).expect("sum a").tags,
        vec!["rust", "work"]
    );
    assert_eq!(
        store.get_conversation(conv_b).expect("conv b").tags,
        vec!["rust"]
    );
    assert_eq!(
        store.list_tags().expect("list tags"),
        vec![("rust".to_owned(), 2), ("work".to_owned(), 1)]
    );
    assert_eq!(
        store
            .list_conversations_by_tag("work")
            .expect("by tag")
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        vec![conv_a]
    );

    // (a2) Truncated/empty `conversation_tags` with unnormalized, duplicate, invalid, and excess
    // entries in `conversations.tags_json` is normalized, deduplicated, sorted, and capped.
    let library = Library::create();
    let conv_c = library.conversations[0];
    let mut excess_tags: Vec<String> = (0..(shale_core::MAX_TAGS_PER_CONVERSATION + 4))
        .map(|i| format!("  #Tag {i:02} "))
        .collect();
    excess_tags.push("tag-00".to_owned());
    excess_tags.push("   ###  ".to_owned());
    let raw_json = serde_json::to_string(&excess_tags).expect("serialize tags");
    library.sql(&format!(
        "DELETE FROM conversation_tags;
         UPDATE conversations SET tags_json = '{}' WHERE id = '{conv_c}';",
        raw_json.replace('\'', "''")
    ));

    let (store, _) = library.salvage();
    let expected: Vec<String> = (0..shale_core::MAX_TAGS_PER_CONVERSATION)
        .map(|i| format!("tag-{i:02}"))
        .collect();
    assert_eq!(
        store.get_conversation(conv_c).expect("conv c").tags,
        expected
    );
    assert_eq!(
        store
            .list_tags()
            .expect("list tags")
            .into_iter()
            .map(|(tag, count)| {
                assert_eq!(count, 1);
                tag
            })
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn partial_conversation_tags_and_tags_json_are_merged_cleanly() {
    let library = Library::create();
    let store = open(&library.path);
    let conv_merged = library.conversations[0];
    let conv_stale_json = library.conversations[1];
    store
        .set_conversation_tags(conv_merged, &["alpha".into(), "gamma".into()])
        .expect("set merged tags");
    store
        .set_conversation_tags(conv_stale_json, &["kept-a".into(), "kept-b".into()])
        .expect("set stale tags");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);

    // Drop one row from `conversation_tags` while `tags_json` holds extra valid tags, and
    // verify stale `tags_json = '[]'` still rebuilds from `conversation_tags`.
    library.sql(&format!(
        "DELETE FROM conversation_tags WHERE conversation_id = '{conv_merged}' AND tag = 'alpha';
         UPDATE conversations
         SET tags_json = '[\"  #Beta \", \"gamma\", \"Delta\"]'
         WHERE id = '{conv_merged}';
         UPDATE conversations SET tags_json = '[]' WHERE id = '{conv_stale_json}';"
    ));

    let (store, report) = library.salvage();
    assert!(
        report.incomplete_tables.is_empty(),
        "unexpected incomplete_tables: {:?}",
        report.incomplete_tables
    );
    assert_eq!(
        store.get_conversation(conv_merged).expect("merged").tags,
        vec!["beta", "delta", "gamma"]
    );
    assert_eq!(
        store.get_conversation(conv_stale_json).expect("stale").tags,
        vec!["kept-a", "kept-b"]
    );
    assert_eq!(
        store.list_tags().expect("list tags"),
        vec![
            ("beta".to_owned(), 1),
            ("delta".to_owned(), 1),
            ("gamma".to_owned(), 1),
            ("kept-a".to_owned(), 1),
            ("kept-b".to_owned(), 1),
        ]
    );
    assert_eq!(
        store
            .list_conversations_by_tag("beta")
            .expect("by beta")
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>(),
        vec![conv_merged]
    );
}

#[test]
fn malformed_tags_json_is_repaired_without_losing_conversation_tags() {
    let library = Library::create();
    let store = open(&library.path);
    let conv_bad_json = library.conversations[0];
    let conv_non_array = library.conversations[1];
    let conv_mixed = library.conversations[2];
    let conv_blob = library.conversations[3];
    // Include an empty conversation (no messages) to verify malformed `tags_json` does not
    // cause `drop_undecodable_rows` to discard the conversation row or its tags.
    let empty_conv = Conversation::new("Empty Tagged Chat");
    store.create_conversation(&empty_conv).expect("empty chat");

    store
        .set_conversation_tags(conv_bad_json, &["alpha".into(), "beta".into()])
        .expect("tags bad json");
    store
        .set_conversation_tags(conv_non_array, &["gamma".into()])
        .expect("tags non array");
    store
        .set_conversation_tags(conv_mixed, &["delta".into()])
        .expect("tags mixed");
    store
        .set_conversation_tags(conv_blob, &["zeta".into()])
        .expect("tags blob");
    store
        .set_conversation_tags(empty_conv.id, &["solo".into()])
        .expect("tags empty");
    checkpoint_store_wal(&store).expect("checkpoint");
    drop(store);

    library.sql(&format!(
        "UPDATE conversations SET tags_json = '{{not valid json' WHERE id = '{conv_bad_json}';
         UPDATE conversations SET tags_json = '{{\"tag\": \"nope\"}}' WHERE id = '{conv_non_array}';
         UPDATE conversations SET tags_json = '[\"  #Rescued Tag \", 42, null, \"###\"]' WHERE id = '{conv_mixed}';
         UPDATE conversations SET tags_json = x'ff' WHERE id = '{conv_blob}';
         UPDATE conversations SET tags_json = '[unterminated' WHERE id = '{}';",
        empty_conv.id
    ));

    let (store, report) = library.salvage();
    assert!(
        report.incomplete_tables.is_empty(),
        "unexpected incomplete_tables: {:?}",
        report.incomplete_tables
    );
    assert_eq!(report.missing_conversations, NOTHING_MISSING);

    let loaded_bad = store.get_conversation(conv_bad_json).expect("bad json");
    assert_eq!(loaded_bad.title, "Chat 0");
    assert_eq!(loaded_bad.tags, vec!["alpha", "beta"]);

    let loaded_non_array = store.get_conversation(conv_non_array).expect("non array");
    assert_eq!(loaded_non_array.title, "Chat 1");
    assert_eq!(loaded_non_array.tags, vec!["gamma"]);

    let loaded_mixed = store.get_conversation(conv_mixed).expect("mixed");
    assert_eq!(loaded_mixed.title, "Chat 2");
    assert_eq!(loaded_mixed.tags, vec!["delta", "rescued-tag"]);

    let loaded_blob = store.get_conversation(conv_blob).expect("blob");
    assert_eq!(loaded_blob.title, "Chat 3");
    assert_eq!(loaded_blob.tags, vec!["zeta"]);

    let loaded_empty = store.get_conversation(empty_conv.id).expect("empty");
    assert_eq!(loaded_empty.title, "Empty Tagged Chat");
    assert_eq!(loaded_empty.tags, vec!["solo"]);

    assert_eq!(
        store.list_tags().expect("list tags"),
        vec![
            ("alpha".to_owned(), 1),
            ("beta".to_owned(), 1),
            ("delta".to_owned(), 1),
            ("gamma".to_owned(), 1),
            ("rescued-tag".to_owned(), 1),
            ("solo".to_owned(), 1),
            ("zeta".to_owned(), 1),
        ]
    );
}
