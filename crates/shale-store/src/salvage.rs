//! Copies everything still readable out of a damaged database.
//!
//! [`salvage_database`] never opens the damaged files with SQLite, because even
//! a read can recover, checkpoint, or delete a WAL. It copies them into a work
//! directory first, reads that copy, and writes the rows to a new database.
//!
//! Tables are read in rowid order without indexes, so a damaged index costs
//! nothing. Around a damaged place, the rowids in between are tried and then
//! looked up through the indexes, so that it costs only the rows stored on it.
//! The indexes and the stored message counts also tell how many rows are missing.

mod reader;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::config::DbConfig;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, Row, Statement, Transaction, params, params_from_iter};

use crate::db::{
    LOCAL_PRIVATE_TEXT_FLAG, SEED_PRESETS_FLAG, SEED_PROMPT_TEMPLATES_FLAG, SEED_PROVIDERS_FLAG,
    SQLITE_SIDECAR_SUFFIXES, Store, reject_symlink_or_non_file, sidecar_path,
};
use crate::error::{StoreError, StoreResult};
use crate::integrity::{checkpoint_store_wal, quick_check_store};
use crate::migrations::{branch_choices_backfill, latest_version, usage_ledger_backfill};
use crate::repo::{KEYED_ROW_CHECKS, ROW_CHECKS, RowCheck};
use crate::secrets::MemorySecretStore;
use reader::{TableReader, key_bytes, read_key_index, read_other_rowids};

/// Title given to a conversation whose messages survived but whose own row did not.
const RECOVERED_CONVERSATION_TITLE: &str = "Recovered conversation";

/// Tables that `Store::open` fills with defaults, and the setting that records it.
const SEEDED_TABLES: [(&str, &str); 3] = [
    ("presets", SEED_PRESETS_FLAG),
    ("provider_configs", SEED_PROVIDERS_FLAG),
    ("prompt_templates", SEED_PROMPT_TEMPLATES_FLAG),
];

/// Rows of the damaged database that are not in the new one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MissingRows {
    /// Rows that certainly existed and could not be read.
    pub known: u64,
    /// Nothing readable says how many rows there were, so more may be missing.
    pub maybe_more: bool,
}

impl MissingRows {
    const UNKNOWN: Self = Self {
        known: 0,
        maybe_more: true,
    };

    /// Whether every row is known to have been read.
    #[must_use]
    pub const fn is_none(self) -> bool {
        self.known == 0 && !self.maybe_more
    }
}

/// What [`salvage_database`] managed to read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SalvageReport {
    /// Conversations in the new database, including those that were created for
    /// messages without one.
    pub conversations: u64,
    /// Messages in the new database.
    pub messages: u64,
    pub missing_conversations: MissingRows,
    pub missing_messages: MissingRows,
    /// Tables from which at least some rows may be missing.
    pub incomplete_tables: Vec<&'static str>,
}

impl SalvageReport {
    /// Whether every conversation and every message could be read.
    #[must_use]
    pub const fn history_complete(&self) -> bool {
        self.missing_conversations.is_none() && self.missing_messages.is_none()
    }

    /// Returns `true` when the chat history was damaged and none of its
    /// conversations, or none of its messages, could be read.
    ///
    /// A history that was read completely and is simply empty is not lost.
    #[must_use]
    pub const fn history_lost(&self) -> bool {
        (self.conversations == 0 && !self.missing_conversations.is_none())
            || (self.messages == 0 && !self.missing_messages.is_none())
    }

    fn mark_incomplete(&mut self, table: &'static str) {
        if !self.incomplete_tables.contains(&table) {
            self.incomplete_tables.push(table);
        }
    }
}

/// A new, healthy database holding the salvaged rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalvagedDatabase {
    /// Self-contained database file inside the work directory.
    pub path: PathBuf,
    pub report: SalvageReport,
}

/// Copies all readable rows of the database at `damaged` into a new database in
/// `work_dir`, which must be an empty private directory.
///
/// The damaged database and its sidecars are only read. Nothing readable is not
/// an error: the result is then a default database and
/// [`SalvageReport::history_lost`] returns `true`.
///
/// # Errors
///
/// Fails when the damaged files cannot be copied, when reading the copy fails for
/// a reason other than damage, when a newer Shale wrote the database, or when the new database cannot be written, for
/// example on a full disk. This needs free space for about three times the size of
/// the database: the copy, the new database, and its WAL.
pub fn salvage_database(damaged: &Path, work_dir: &Path) -> StoreResult<SalvagedDatabase> {
    let source_path = work_dir.join("damaged.db");
    copy_database_files(damaged, &source_path)?;
    restore_signature(&source_path)?;
    let source = Connection::open(&source_path)?;
    // Load whatever part of the schema is intact instead of rejecting all of it,
    // and detect malformed cells before their contents are used. SQLite reports
    // damage in the first page here; the table reads below then fail as well.
    readable(source.execute_batch("PRAGMA writable_schema = ON; PRAGMA cell_size_check = ON;"))?;
    refuse_newer_schema(&source)?;

    let path = work_dir.join("salvaged.db");
    let store = Store::open(&path, Arc::new(MemorySecretStore::new()))?;
    let report = store.with_conn(|dest| {
        // Rows arrive in an order that breaks foreign keys until the repair step,
        // and per-row triggers would only maintain data that is rebuilt anyway.
        dest.execute_batch("PRAGMA foreign_keys = OFF;")?;
        dest.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        let tx = dest.transaction()?;
        let report = copy_and_repair(&source, &tx)?;
        tx.commit()?;
        Ok(report)
    })?;

    quick_check_store(&store)?;
    let checkpoint = checkpoint_store_wal(&store)?;
    if checkpoint.busy != 0 {
        return Err(StoreError::corrupt(
            "salvaged database",
            "could not write all recovered rows to the new database file",
        ));
    }
    Ok(SalvagedDatabase { path, report })
}

/// Copies the main file and the sidecars that hold data. The `-shm` file is only
/// an index over the WAL, which SQLite rebuilds.
fn copy_database_files(from: &Path, to: &Path) -> StoreResult<()> {
    copy_private_file(from, to)?;
    for suffix in SQLITE_SIDECAR_SUFFIXES {
        let sidecar = sidecar_path(from, suffix);
        reject_symlink_or_non_file(&sidecar)?;
        if suffix != "-shm" && sidecar.exists() {
            copy_private_file(&sidecar, &sidecar_path(to, suffix))?;
        }
    }
    Ok(())
}

/// Fails if a newer Shale wrote the database. This version would leave out the
/// tables and columns that it does not know, without being able to say so.
fn refuse_newer_schema(source: &Connection) -> StoreResult<()> {
    let version: Option<i64> = readable(source.query_row(
        "SELECT MAX(version) FROM schema_migrations",
        [],
        |r| r.get(0),
    ))?
    .flatten();
    match version {
        Some(found) if found > latest_version() => Err(StoreError::SchemaTooNew {
            found,
            supported: latest_version(),
        }),
        _ => Ok(()),
    }
}

/// Writes the fixed first 16 bytes of every SQLite file back into the copy, since
/// SQLite reads nothing from a file without them. This changes no healthy file.
///
/// An empty copy is extended by one page instead, because SQLite deletes the WAL
/// next to an empty file, although it can hold the whole database.
fn restore_signature(copy: &Path) -> StoreResult<()> {
    use std::io::Write as _;

    const DATABASE_HEADER_LEN: u64 = 100;
    const EMPTY_PAGE_LEN: u64 = 4096;
    let mut file = std::fs::OpenOptions::new().write(true).open(copy)?;
    match file.metadata()?.len() {
        0 => file.set_len(EMPTY_PAGE_LEN)?,
        DATABASE_HEADER_LEN.. => file.write_all(b"SQLite format 3\0")?,
        _ => {}
    }
    Ok(())
}

/// Turns errors that come from damaged contents into `None` and returns all
/// others. A failing disk or a lack of memory says nothing about the contents, so
/// rows must not be left out because of it.
fn readable<T>(result: rusqlite::Result<T>) -> StoreResult<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_damage(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn is_damage(err: &rusqlite::Error) -> bool {
    // The queries are fixed, so SQLite rejects one only if the schema is damaged.
    if matches!(err, rusqlite::Error::SqlInputError { .. }) {
        return true;
    }
    matches!(
        err.sqlite_error_code(),
        Some(
            ErrorCode::DatabaseCorrupt
                | ErrorCode::NotADatabase
                // A damaged cell can claim an impossible size.
                | ErrorCode::TooBig
                // `SQLITE_ERROR`: damage in the file header or in the schema.
                | ErrorCode::Unknown
        )
    )
}

fn copy_private_file(from: &Path, to: &Path) -> StoreResult<()> {
    reject_symlink_or_non_file(from)?;
    std::fs::copy(from, to)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    {
        crate::windows_acl::harden_private_file(to)?;
    }
    Ok(())
}

fn copy_and_repair(source: &Connection, dest: &Transaction<'_>) -> StoreResult<SalvageReport> {
    let mut report = SalvageReport::default();
    let schema_intact = readable(
        source
            .prepare("SELECT name, sql FROM sqlite_master")
            .and_then(|mut stmt| {
                let mut rows = stmt.query([])?;
                while rows.next()?.is_some() {}
                Ok(())
            }),
    )?
    .is_some();

    for (table, _) in SEEDED_TABLES {
        dest.execute(&format!("DELETE FROM {table}"), [])?;
    }
    // Set for the new database's own presets, not for the ones copied below.
    dest.execute(
        "DELETE FROM app_settings WHERE key = ?1",
        [LOCAL_PRIVATE_TEXT_FLAG],
    )?;

    let mut tables_without_rows = Vec::new();
    let mut messages_predate_v6 = false;
    let mut chats_store_message_count = false;
    let mut predates_usage_ledger = false;
    for check in ROW_CHECKS {
        let table = check.table;
        let source_columns = readable(table_columns(source, table))?.unwrap_or_default();
        // A table that a later migration adds is legitimately absent from an
        // older database, but only an intact schema can prove that.
        let predates_table = schema_intact && source_columns.is_empty() && !is_initial_table(table);
        let mut missing = if predates_table {
            MissingRows::default()
        } else if source_columns.is_empty() {
            MissingRows::UNKNOWN
        } else {
            copy_table(source, dest, table, &source_columns)?
        };
        let copied_everything = missing.is_none();
        missing.known += drop_undecodable_rows(dest, check)?;
        match table {
            "conversations" => {
                report.missing_conversations = missing;
                chats_store_message_count = source_columns.iter().any(|c| c == "message_count");
            }
            "messages" => {
                missing = compare_with_message_counts(
                    dest,
                    missing,
                    chats_store_message_count && report.missing_conversations.is_none(),
                )?;
                report.missing_messages = missing;
            }
            _ => {}
        }
        if !missing.is_none() {
            report.mark_incomplete(table);
        }
        if (predates_table || !copied_everything) && count_rows(dest, table)? == 0 {
            tables_without_rows.push(table);
        }
        if table == "messages" {
            messages_predate_v6 = !source_columns.iter().any(|column| column == "status");
        }
        if ["messages", "arena_sessions"].contains(&table) && !source_columns.is_empty() {
            predates_usage_ledger |= !source_columns
                .iter()
                .any(|column| column.starts_with("usage_ledger_id"));
        }
    }

    for check in KEYED_ROW_CHECKS {
        let missing = match readable(table_columns(source, check.table))? {
            Some(columns) if !columns.is_empty() => copy_keyed_table(source, dest, check)?,
            // All of these tables were added by a later migration.
            _ if schema_intact => MissingRows::default(),
            _ => MissingRows::UNKNOWN,
        };
        if !missing.is_none() {
            report.mark_incomplete(check.table);
        }
    }

    // Clearing the flag makes the next `Store::open` add the defaults again.
    for (table, seed_flag) in SEEDED_TABLES {
        if tables_without_rows.contains(&table) {
            dest.execute("DELETE FROM app_settings WHERE key = ?1", [seed_flag])?;
        }
    }
    // Salvage does not copy `sync_*` bookkeeping tables, so drop any persisted
    // deferred sync folder parent links copied from `app_settings`.
    dest.execute(
        "DELETE FROM app_settings WHERE key = ?1",
        [crate::sync::DEFERRED_FOLDER_PARENTS_SETTING_KEY],
    )?;

    if messages_predate_v6 {
        dest.execute_batch(BACKFILL_V6_MESSAGE_COLUMNS)?;
    }
    if predates_usage_ledger {
        dest.execute_batch(usage_ledger_backfill())?;
    } else {
        dest.execute_batch(REPAIR_USAGE_LEDGER)?;
    }
    repair_conversations(dest)?;
    reconnect_orphaned_messages(dest)?;
    crate::attachments::repair_attachment_blobs_tx(dest)?;
    dest.execute(
        "DELETE FROM branch_choices
         WHERE conversation_id NOT IN (SELECT id FROM conversations)",
        [],
    )?;
    // A rating goes with its reply, and foreign keys are off during the copy.
    dest.execute(
        "DELETE FROM reply_ratings
         WHERE (message_id IS NOT NULL AND message_id NOT IN (SELECT id FROM messages))
            OR (arena_session_id IS NOT NULL
                AND arena_session_id NOT IN (SELECT id FROM arena_sessions))",
        [],
    )?;
    dest.execute(
        "DELETE FROM message_request_snapshots
         WHERE NOT EXISTS (
             SELECT 1 FROM messages m
             WHERE m.id = message_request_snapshots.message_id
               AND m.conversation_id = message_request_snapshots.conversation_id
         )
            OR conversation_id NOT IN (SELECT id FROM conversations)",
        [],
    )?;
    // Adds only what is missing.
    dest.execute_batch(branch_choices_backfill())?;
    repair_knowledge(dest, &mut report)?;
    repair_conversation_tags(dest)?;
    dest.execute_batch(REBUILD_DERIVED_DATA)?;

    report.conversations = count_rows(dest, "conversations")?;
    report.messages = count_rows(dest, "messages")?;
    Ok(report)
}

/// Fills the message columns that migration 6 derives from JSON columns.
const BACKFILL_V6_MESSAGE_COLUMNS: &str = "
UPDATE messages SET status = COALESCE(json_extract(status_json, '$.status'), 'complete');
UPDATE messages
SET usage_input_tokens = COALESCE(json_extract(usage_json, '$.input_tokens'), 0),
    usage_output_tokens = COALESCE(json_extract(usage_json, '$.output_tokens'), 0),
    usage_reasoning_tokens = COALESCE(json_extract(usage_json, '$.reasoning_tokens'), 0),
    usage_cached_tokens = COALESCE(json_extract(usage_json, '$.cached_tokens'), 0),
    usage_cache_creation_tokens = COALESCE(json_extract(usage_json, '$.cache_creation_tokens'), 0)
WHERE usage_json IS NOT NULL;
";

/// Adds lost ledger rows again from their messages, and drops links of Arena sessions to
/// lost rows. Without this, the number of a lost row is given out again, and saving the old
/// message or session then changes the entry of another request. The number 0 stays: it
/// marks an imported attempt, which is not counted here.
const REPAIR_USAGE_LEDGER: &str = "
INSERT OR IGNORE INTO usage_ledger (id, source, provider_id, model_id, occurred_at, input_tokens,
    output_tokens, reasoning_tokens, cached_tokens, cache_creation_tokens, generated_images, pricing_json, request_count)
SELECT usage_ledger_id, 'chat', provider_id, model_id, created_at, usage_input_tokens,
    COALESCE(usage_output_tokens, 0), COALESCE(usage_reasoning_tokens, 0),
    COALESCE(usage_cached_tokens, 0), COALESCE(usage_cache_creation_tokens, 0),
    generated_images, pricing_json,
    CASE WHEN json_valid(tool_calls_json) AND json_array_length(tool_calls_json) > 0
         THEN (SELECT MAX(COALESCE(json_extract(call.value, '$.round_index'), 0))
               FROM json_each(tool_calls_json) call) + 1 + (status IN ('complete', 'ended_early'))
         ELSE 1 END
FROM messages
WHERE typeof(usage_ledger_id) = 'integer' AND usage_ledger_id BETWEEN 1 AND 281474976710655
  AND usage_input_tokens IS NOT NULL AND provider_id IS NOT NULL AND model_id IS NOT NULL
  AND usage_ledger_id NOT IN (SELECT id FROM usage_ledger);
UPDATE arena_sessions SET usage_ledger_ids_json =
    CASE WHEN json_valid(usage_ledger_ids_json) THEN (
        SELECT json_group_object(key, value) FROM json_each(usage_ledger_ids_json)
        WHERE value = 0 OR value IN (SELECT id FROM usage_ledger)
    ) ELSE '{}' END;
";

/// Recreates sidebar summaries and both search indexes from the copied rows.
const REBUILD_DERIVED_DATA: &str = "
UPDATE conversations
SET message_count = (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = conversations.id),
    last_preview = (
        SELECT substr(m.content, 1, 160) FROM messages m
        WHERE m.conversation_id = conversations.id
        ORDER BY m.created_at DESC, m.seq DESC LIMIT 1
    );
INSERT INTO messages_fts(rowid, content, reasoning, tool_text, attachment_text, conversation_id, message_id)
SELECT seq,
       shale_fts_text(content),
       shale_fts_text(COALESCE(reasoning, '')),
       shale_fts_text(shale_fts_tool_text(tool_calls_json)),
       CASE WHEN attachments_json = '[]' THEN '' ELSE COALESCE((
           SELECT shale_fts_text(COALESCE(
               shale_fts_join_bounded(
                   shale_fts_attachment_entry(
                       json_extract(j.value, '$.name'),
                       json_extract(j.value, '$.mime_type'),
                       json_extract(j.value, '$.kind'),
                       json_extract(j.value, '$.path'),
                       json_extract(j.value, '$.data_base64'),
                       CASE WHEN ab.sha256 IS NOT NULL THEN substr(ab.bytes, 1, 131072) END,
                       ab.size
                   )
               ),
               ''
           ))
           FROM json_each(
               CASE
                   WHEN json_valid(messages.attachments_json)
                    AND json_type(messages.attachments_json) = 'array'
                   THEN messages.attachments_json
                   ELSE '[]'
               END
           ) j
           LEFT JOIN attachment_blobs ab
             ON json_type(j.value) = 'object'
            AND json_extract(j.value, '$.data_base64') IS NULL
            AND ab.sha256 = json_extract(j.value, '$.blob_sha256')
            AND shale_fts_is_textual_attachment(
                   json_extract(j.value, '$.name'),
                   json_extract(j.value, '$.mime_type'),
                   json_extract(j.value, '$.kind')
                ) = 1
       ), '') END,
       conversation_id,
       id
FROM messages
WHERE status NOT IN ('pending', 'streaming');
INSERT INTO conversations_fts_keys(conversation_id)
SELECT id FROM conversations;
INSERT INTO conversations_fts(rowid, title, conversation_id)
SELECT k.fts_rowid, shale_fts_text(c.title), c.id
FROM conversations c
JOIN conversations_fts_keys k ON k.conversation_id = c.id;
INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES ('rebuild');
";

/// Whether schema version 1 already had `table`.
fn is_initial_table(table: &str) -> bool {
    ![
        "prompt_templates",
        "usage_ledger",
        "reply_ratings",
        "attachment_blobs",
        "message_request_snapshots",
        "conversation_tags",
    ]
    .contains(&table)
        && !table.starts_with("knowledge_")
}

fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT name FROM pragma_table_info(?1)")?
        .query_map([table], |r| r.get(0))?
        .collect()
}

fn count_rows(conn: &Connection, table: &str) -> StoreResult<u64> {
    let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))?;
    Ok(count.unsigned_abs())
}

/// Compares the copied messages with the number that each conversation stores.
///
/// This also finds messages that disappeared without a read error. `counts_all`
/// says that every conversation was read and stores a number, so that the numbers
/// cover all messages.
fn compare_with_message_counts(
    dest: &Transaction<'_>,
    missing: MissingRows,
    counts_all: bool,
) -> StoreResult<MissingRows> {
    // `TOTAL` cannot overflow if a damaged number is huge.
    let short: i64 = dest.query_row(
        "SELECT CAST(TOTAL(MAX(0, c.message_count - (
             SELECT COUNT(*) FROM messages m WHERE m.conversation_id = c.id
         ))) AS INTEGER) FROM conversations c",
        [],
        |r| r.get(0),
    )?;
    let short = short.unsigned_abs();
    Ok(if counts_all && missing.maybe_more {
        MissingRows {
            known: short,
            maybe_more: false,
        }
    } else {
        MissingRows {
            known: missing.known.max(short),
            ..missing
        }
    })
}

/// Writes rows to the new database and remembers which ones it has.
struct RowCopier<'a> {
    insert: Statement<'a>,
    /// Position of the unique text column among the copied columns.
    key_position: usize,
    /// Position of the column that is the rowid itself, if the table has one.
    rowid_position: Option<usize>,
    /// Rowid of each key according to the index, which can be right where the
    /// table is damaged.
    indexed_rowids: &'a BTreeMap<Vec<u8>, i64>,
    keys: HashSet<Vec<u8>>,
    last_key: Vec<u8>,
    /// Rows that were read but do not fit into the table.
    rejected: u64,
}

impl RowCopier<'_> {
    /// Copies a row with the rowid in column 0, unless its key was copied before.
    fn copy(&mut self, row: &Row<'_>) -> StoreResult<()> {
        // A new rowid could not be assigned behind a damaged one near the limit.
        const HIGHEST_PLAUSIBLE_ROWID: i64 = 1 << 48;

        let key = key_bytes(row.get_ref(self.key_position + 1)?);
        self.last_key.clone_from(&key);
        if self.keys.contains(&key) {
            return Ok(());
        }
        let column_count = self.insert.parameter_count();
        let mut values = (1..=column_count)
            .map(|index| row.get_ref(index))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if let Some(position) = self.rowid_position {
            let stored = row.get(0)?;
            let rowid = self.indexed_rowids.get(&key).copied().unwrap_or(stored);
            values[position] = if (1..HIGHEST_PLAUSIBLE_ROWID).contains(&rowid) {
                ValueRef::Integer(rowid)
            } else {
                ValueRef::Null
            };
        }
        let mut inserted = self.insert.execute(params_from_iter(&values))? > 0;
        if !inserted && let Some(position) = self.rowid_position {
            // Another row has this rowid, because one of the two is damaged.
            values[position] = ValueRef::Null;
            inserted = self.insert.execute(params_from_iter(&values))? > 0;
        }
        if !inserted {
            self.rejected += 1;
        }
        self.keys.insert(key);
        Ok(())
    }
}

/// Copies the readable rows of `table` and returns how many are missing.
fn copy_table(
    source: &Connection,
    dest: &Transaction<'_>,
    table: &str,
    source_columns: &[String],
) -> StoreResult<MissingRows> {
    let columns: Vec<String> = table_columns(dest, table)?
        .into_iter()
        .filter(|column| source_columns.contains(column))
        .collect();
    let key = match table {
        "app_settings" => "key",
        "attachment_blobs" => "sha256",
        "message_request_snapshots" => "message_id",
        _ => "id",
    };
    let Some(key_position) = columns.iter().position(|column| column == key) else {
        return Ok(MissingRows::UNKNOWN);
    };
    let column_list = columns.join(", ");
    let placeholders = vec!["?"; columns.len()].join(", ");
    // The new database already has its own settings; the user's values win.
    let on_conflict = if table == "app_settings" {
        "REPLACE"
    } else {
        "IGNORE"
    };
    let Some(mut reader) = TableReader::new(source, table, &column_list)? else {
        return Ok(MissingRows::UNKNOWN);
    };
    let key_index = read_key_index(source, table, key)?;
    let mut copier = RowCopier {
        insert: dest.prepare(&format!(
            "INSERT OR {on_conflict} INTO {table} ({column_list}) VALUES ({placeholders})"
        ))?,
        key_position,
        rowid_position: columns.iter().position(|column| column == "seq"),
        indexed_rowids: &key_index.rowids,
        keys: HashSet::new(),
        last_key: Vec::new(),
        rejected: 0,
    };

    let highest_rowid = key_index.rowids.values().max().copied();
    reader.read_all(highest_rowid.filter(|_| key_index.undamaged), &mut |row| {
        copier.copy(row)
    })?;

    let mut missing = BTreeSet::new();
    for (key, &rowid) in &key_index.rowids {
        if copier.keys.contains(key) {
            continue;
        }
        let found = reader.read_one(rowid, &mut |row| copier.copy(row))?;
        // A row with another key means that the index entry is damaged, unless that
        // key has an entry of its own.
        let entry_is_damaged = found && !key_index.rowids.contains_key(&copier.last_key);
        if !copier.keys.contains(key) && !entry_is_damaged {
            missing.insert(rowid);
        }
    }

    let mut all_known = key_index.undamaged && key_index.rowids.len() >= copier.keys.len();
    if !all_known {
        let others = read_other_rowids(source, table, key)?;
        for rowid in others.rowids {
            if !reader.has_read(rowid) && !reader.read_one(rowid, &mut |row| copier.copy(row))? {
                missing.insert(rowid);
            }
        }
        all_known = reader.is_undamaged()
            || others
                .undamaged_len
                .is_some_and(|len| len >= copier.keys.len());
    }
    Ok(MissingRows {
        known: missing.len() as u64 + copier.rejected,
        maybe_more: !all_known,
    })
}

/// Copies the readable rows of a table without a rowid, which is stored in the order of
/// its primary key: from the start and, if there is damage, from the end as well.
fn copy_keyed_table(
    source: &Connection,
    dest: &Transaction<'_>,
    check: &RowCheck,
) -> StoreResult<MissingRows> {
    // Damaged tree links can lead back to the same pages over and over.
    const REPEATS_LIMIT: u32 = 100_000;

    let RowCheck {
        table,
        columns,
        decode,
    } = check;
    let key: Vec<String> = dest
        .prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")?
        .query_map([table], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut undecodable = 0;
    for direction in ["ASC", "DESC"] {
        let order = key
            .iter()
            .map(|column| format!("{column} {direction}"))
            .collect::<Vec<_>>()
            .join(", ");
        let Some(mut stmt) = readable(source.prepare(&format!(
            "SELECT {columns} FROM {table} NOT INDEXED ORDER BY {order}"
        )))?
        else {
            return Ok(MissingRows::UNKNOWN);
        };
        let column_count = stmt.column_count();
        let mut insert = dest.prepare(&format!(
            "INSERT OR IGNORE INTO {table} ({columns}) VALUES ({})",
            vec!["?"; column_count].join(", ")
        ))?;
        let mut repeats_left = REPEATS_LIMIT;
        let mut rows = stmt.query([])?;
        let complete = loop {
            let Some(next) = readable(rows.next())? else {
                break false;
            };
            let Some(row) = next else {
                break true;
            };
            if decode(row).is_err() {
                undecodable += 1;
            } else {
                let values = (0..column_count)
                    .map(|index| row.get_ref(index))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if insert.execute(params_from_iter(&values))? > 0 {
                    continue;
                }
            }
            if repeats_left == 0 {
                break false;
            }
            repeats_left -= 1;
        };
        if complete {
            return Ok(MissingRows {
                known: undecodable,
                maybe_more: direction == "DESC",
            });
        }
    }
    Ok(MissingRows {
        known: undecodable,
        maybe_more: true,
    })
}

/// Deletes rows whose contents were damaged without SQLite noticing, and returns
/// their number.
fn drop_undecodable_rows(dest: &Transaction<'_>, check: &RowCheck) -> StoreResult<u64> {
    let RowCheck {
        table,
        columns,
        decode,
    } = check;
    let mut undecodable = Vec::new();
    {
        let mut stmt = dest.prepare(&format!("SELECT {columns}, rowid AS row_id FROM {table}"))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if decode(row).is_err() {
                undecodable.push(row.get::<_, i64>("row_id")?);
            }
        }
    }
    for rowid in &undecodable {
        dest.execute(&format!("DELETE FROM {table} WHERE rowid = ?1"), [rowid])?;
    }
    Ok(undecodable.len() as u64)
}

/// Restores references between folders, conversations, and messages.
fn repair_conversations(dest: &Transaction<'_>) -> StoreResult<()> {
    dest.execute(
        "INSERT INTO conversations (id, title, created_at, updated_at)
         SELECT conversation_id, ?1, MIN(created_at), MAX(created_at) FROM messages
         WHERE conversation_id NOT IN (SELECT id FROM conversations)
         GROUP BY conversation_id",
        [RECOVERED_CONVERSATION_TITLE],
    )?;
    dest.execute_batch(
        "UPDATE folders SET parent_id = NULL
         WHERE parent_id IS NOT NULL
           AND (parent_id = id OR parent_id NOT IN (SELECT id FROM folders));
         UPDATE conversations SET folder_id = NULL
         WHERE folder_id NOT IN (SELECT id FROM folders);
         DELETE FROM conversation_tags
         WHERE conversation_id NOT IN (SELECT id FROM conversations);
         UPDATE conversations SET active_leaf = NULL
         WHERE active_leaf NOT IN (SELECT id FROM messages);",
    )?;
    // Break any surviving multi-node folder cycles so tree walks always terminate.
    // Only clear `parent_id` on an actual cycle member and update `parents` in-loop so
    // non-cycle ancestors leading into a cycle keep their valid parent link.
    let links: Vec<(String, Option<String>)> = dest
        .prepare("SELECT id, parent_id FROM folders WHERE parent_id IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut parents: HashMap<&str, &str> = links
        .iter()
        .filter_map(|(id, parent)| Some((id.as_str(), parent.as_deref()?)))
        .collect();
    let mut verified_acyclic: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (id, _) in &links {
        let mut path = Vec::new();
        let mut in_path: HashMap<&str, usize> = HashMap::new();
        let mut cursor = id.as_str();
        loop {
            if verified_acyclic.contains(cursor) {
                break;
            }
            let Some(&parent) = parents.get(cursor) else {
                break;
            };
            in_path.insert(cursor, path.len());
            path.push(cursor);
            if in_path.contains_key(parent) {
                // `cursor -> parent -> ... -> cursor` is a cycle; break `cursor`'s outgoing edge.
                dest.execute(
                    "UPDATE folders SET parent_id = NULL WHERE id = ?1",
                    [cursor],
                )?;
                parents.remove(cursor);
                break;
            }
            cursor = parent;
        }
        verified_acyclic.extend(path);
    }
    Ok(())
}

/// Extracts any valid string tag candidates from a surviving `conversations.tags_json`
/// cell, ignoring malformed JSON, non-array payloads, and non-string entries.
fn parse_surviving_tags_json(raw: ValueRef<'_>) -> Vec<String> {
    let Ok(text) = raw.as_str() else {
        return Vec::new();
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(text)
    else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| match item {
            serde_json::Value::String(tag) => Some(tag),
            _ => None,
        })
        .collect()
}

/// Reconciles `conversation_tags` and `conversations.tags_json` for every surviving
/// conversation.
///
/// Valid normalized tags from both sources are unioned (preserving surviving
/// `conversation_tags` rows first and filling up to `MAX_TAGS_PER_CONVERSATION`
/// from valid `conversations.tags_json` entries), sorted canonically, and written
/// back to both `conversation_tags` and `conversations.tags_json`.
fn repair_conversation_tags(dest: &Transaction<'_>) -> StoreResult<()> {
    let mut tags_by_conversation: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt = dest.prepare("SELECT conversation_id, tag FROM conversation_tags")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let conversation_id: String = row.get(0)?;
            let tag: String = row.get(1)?;
            tags_by_conversation
                .entry(conversation_id)
                .or_default()
                .push(tag);
        }
    }

    let mut conversations: Vec<(String, Vec<String>)> = Vec::new();
    {
        let mut stmt = dest.prepare("SELECT id, tags_json FROM conversations")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let json_tags = parse_surviving_tags_json(row.get_ref(1)?);
            conversations.push((id, json_tags));
        }
    }

    dest.execute("DELETE FROM conversation_tags", [])?;
    let mut insert_tag =
        dest.prepare("INSERT INTO conversation_tags (conversation_id, tag) VALUES (?1, ?2)")?;
    let mut update_tags_json =
        dest.prepare("UPDATE conversations SET tags_json = ?2 WHERE id = ?1")?;

    for (id, json_tags) in conversations {
        let mut merged =
            shale_core::normalize_tags(tags_by_conversation.remove(&id).unwrap_or_default());
        if merged.len() < shale_core::MAX_TAGS_PER_CONVERSATION {
            for tag in shale_core::normalize_tags(json_tags) {
                if merged.len() >= shale_core::MAX_TAGS_PER_CONVERSATION {
                    break;
                }
                if !merged.contains(&tag) {
                    merged.push(tag);
                }
            }
            merged.sort();
        }
        for tag in &merged {
            insert_tag.execute(params![&id, tag])?;
        }
        let tags_json = serde_json::to_string(&merged)?;
        update_tags_json.execute(params![&id, tags_json])?;
    }
    Ok(())
}

/// Attaches messages whose parent was lost to the message written before them.
///
/// A conversation with a missing parent does not load at all, and making the
/// message a root would hide everything before the gap on another branch.
fn reconnect_orphaned_messages(dest: &Transaction<'_>) -> StoreResult<()> {
    const MISSING_PARENT: &str = "m.parent_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM messages p
        WHERE p.id = m.parent_id AND p.conversation_id = m.conversation_id)";

    let damaged_conversations: Vec<String> = dest
        .prepare(&format!(
            "SELECT DISTINCT m.conversation_id FROM messages m WHERE {MISSING_PARENT}"
        ))?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;

    let mut set_parent = dest.prepare("UPDATE messages SET parent_id = ?2 WHERE id = ?1")?;
    for conversation_id in damaged_conversations {
        let messages: Vec<(String, Option<String>)> = dest
            .prepare_cached(
                "SELECT id, parent_id FROM messages WHERE conversation_id = ?1
                 ORDER BY created_at, seq",
            )?
            .query_map([&conversation_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut parents: HashMap<&str, Option<&str>> = messages
            .iter()
            .map(|(id, parent)| (id.as_str(), parent.as_deref()))
            .collect();

        for (index, (id, parent)) in messages.iter().enumerate() {
            if parent
                .as_deref()
                .is_none_or(|parent| parents.contains_key(parent))
            {
                continue;
            }
            let previous = index
                .checked_sub(1)
                .map(|previous| messages[previous].0.as_str())
                .filter(|previous| !descends_from(&parents, previous, id));
            set_parent.execute(params![id, previous])?;
            parents.insert(id, previous);
        }
    }
    Ok(())
}

/// Whether `ancestor` is reachable from `id` by following parents. Imported
/// messages can be stored before their parent, so storage order proves nothing.
fn descends_from(parents: &HashMap<&str, Option<&str>>, id: &str, ancestor: &str) -> bool {
    let mut current = Some(id);
    for _ in 0..=parents.len() {
        match current {
            Some(id) if id == ancestor => return true,
            Some(id) => current = parents.get(id).copied().flatten(),
            None => return false,
        }
    }
    // More steps than messages: the parents already form a loop.
    true
}

/// Drops an incomplete knowledge index but keeps the registered folders.
///
/// Re-indexing skips files whose stored hash is unchanged, so a document that
/// lost passages would never regain them. The files themselves are on disk.
fn repair_knowledge(dest: &Transaction<'_>, report: &mut SalvageReport) -> StoreResult<()> {
    let damaged = [
        "knowledge_folders",
        "knowledge_documents",
        "knowledge_chunks",
    ]
    .iter()
    .any(|table| report.incomplete_tables.contains(table));
    if damaged {
        dest.execute_batch(
            "DELETE FROM knowledge_chunks;
             DELETE FROM knowledge_documents;
             UPDATE knowledge_folders
             SET doc_count = 0, chunk_count = 0, last_indexed_at = NULL,
                 index_report_json = NULL;",
        )?;
        report.mark_incomplete("knowledge_chunks");
    }
    dest.execute(
        "DELETE FROM conversation_knowledge_folders
         WHERE conversation_id NOT IN (SELECT id FROM conversations)
            OR folder_id NOT IN (SELECT id FROM knowledge_folders)",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::ffi;

    use super::*;

    #[test]
    fn only_damage_counts_as_unreadable() {
        let failure = |code| {
            readable::<()>(Err(rusqlite::Error::SqliteFailure(
                ffi::Error::new(code),
                None,
            )))
        };
        for damage in [
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_CORRUPT_INDEX,
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_TOOBIG,
        ] {
            assert!(matches!(failure(damage), Ok(None)), "{damage}");
        }
        for other in [
            ffi::SQLITE_IOERR,
            ffi::SQLITE_IOERR_READ,
            ffi::SQLITE_NOMEM,
            ffi::SQLITE_FULL,
            ffi::SQLITE_BUSY,
            ffi::SQLITE_CANTOPEN,
        ] {
            assert!(failure(other).is_err(), "{other}");
        }
    }

    #[test]
    fn every_table_is_copied_or_known_to_be_derived() {
        // Written by SQLite and the migrations, or rebuilt from copied rows.
        const DERIVED: [&str; 7] = [
            "sqlite_",
            // With these tables, a chat that could not be rescued would look like one that the
            // user deleted, and sync would delete it on the other devices.
            "sync_",
            "fts_purge_queue",
            "schema_migrations",
            "messages_fts",
            "conversations_fts",
            "knowledge_chunks_fts",
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(
            dir.path().join("shale.db"),
            Arc::new(MemorySecretStore::new()),
        )
        .expect("open");
        let tables: Vec<String> = store
            .with_conn(|conn| {
                Ok(conn
                    .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .expect("tables");
        for table in tables {
            assert!(
                DERIVED.iter().any(|derived| table.starts_with(derived))
                    || ROW_CHECKS
                        .iter()
                        .chain(KEYED_ROW_CHECKS)
                        .any(|check| check.table == table),
                "`{table}` is lost in a recovery: add it to `ROW_CHECKS`"
            );
        }
    }
}
