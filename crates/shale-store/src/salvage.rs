//! Copies everything still readable out of a damaged database.
//!
//! [`salvage_database`] never opens the damaged files with SQLite, because even
//! a read can recover, checkpoint, or delete a WAL. It copies them into a work
//! directory first, reads that copy, and writes the rows to a new database.
//!
//! Tables are read in rowid order without indexes, so a damaged index costs
//! nothing, and a damaged table page costs only the rows stored on it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, Row, Statement, Transaction, params, params_from_iter};

use crate::db::{
    SEED_PRESETS_FLAG, SEED_PROMPT_TEMPLATES_FLAG, SEED_PROVIDERS_FLAG, SQLITE_SIDECAR_SUFFIXES,
    Store, reject_symlink_or_non_file, sidecar_path,
};
use crate::error::{StoreError, StoreResult};
use crate::integrity::{checkpoint_store_wal, quick_check_store};
use crate::repo::{ROW_CHECKS, RowCheck};
use crate::secrets::MemorySecretStore;

/// Title given to a conversation whose messages survived but whose own row did not.
const RECOVERED_CONVERSATION_TITLE: &str = "Recovered conversation";

/// Tables that `Store::open` fills with defaults, and the setting that records it.
const SEEDED_TABLES: [(&str, &str); 3] = [
    ("presets", SEED_PRESETS_FLAG),
    ("provider_configs", SEED_PROVIDERS_FLAG),
    ("prompt_templates", SEED_PROMPT_TEMPLATES_FLAG),
];

/// What [`salvage_database`] managed to read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SalvageReport {
    /// Conversations in the new database.
    pub conversations: u64,
    /// Messages in the new database.
    pub messages: u64,
    /// Tables from which at least some rows may be missing.
    pub incomplete_tables: Vec<&'static str>,
}

impl SalvageReport {
    /// Returns `true` when the chat history was damaged and none of its
    /// conversations, or none of its messages, could be read.
    ///
    /// A history that was read completely and is simply empty is not lost.
    #[must_use]
    pub fn history_lost(&self) -> bool {
        let incomplete = |table| self.incomplete_tables.contains(&table);
        (self.conversations == 0 && incomplete("conversations"))
            || (self.messages == 0 && incomplete("messages"))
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
/// a reason other than damage, or when the new database cannot be written, for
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

/// Writes the fixed first 16 bytes of every SQLite file back into the copy, since
/// SQLite reads nothing from a file without them. This changes no healthy file.
fn restore_signature(copy: &Path) -> StoreResult<()> {
    use std::io::Write as _;

    const DATABASE_HEADER_LEN: u64 = 100;
    let mut file = std::fs::OpenOptions::new().write(true).open(copy)?;
    if file.metadata()?.len() >= DATABASE_HEADER_LEN {
        file.write_all(b"SQLite format 3\0")?;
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

    let mut tables_without_rows = Vec::new();
    let mut messages_predate_v6 = false;
    for check in ROW_CHECKS {
        let table = check.table;
        let source_columns = readable(table_columns(source, table))?.unwrap_or_default();
        // A table that a later migration adds is legitimately absent from an
        // older database, but only an intact schema can prove that.
        let predates_table = schema_intact && source_columns.is_empty() && !is_initial_table(table);
        let copied_everything = predates_table
            || (!source_columns.is_empty() && copy_table(source, dest, table, &source_columns)?);
        let dropped = drop_undecodable_rows(dest, check)?;
        if !copied_everything || dropped {
            report.mark_incomplete(table);
        }
        if (predates_table || !copied_everything) && count_rows(dest, table)? == 0 {
            tables_without_rows.push(table);
        }
        if table == "messages" {
            messages_predate_v6 = !source_columns.iter().any(|column| column == "status");
        }
    }

    // Clearing the flag makes the next `Store::open` add the defaults again.
    for (table, seed_flag) in SEEDED_TABLES {
        if tables_without_rows.contains(&table) {
            dest.execute("DELETE FROM app_settings WHERE key = ?1", [seed_flag])?;
        }
    }

    if messages_predate_v6 {
        dest.execute_batch(BACKFILL_V6_MESSAGE_COLUMNS)?;
    }
    repair_conversations(dest)?;
    reconnect_orphaned_messages(dest)?;
    repair_knowledge(dest, &mut report)?;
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

/// Recreates sidebar summaries and both search indexes from the copied rows.
const REBUILD_DERIVED_DATA: &str = "
UPDATE conversations
SET message_count = (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = conversations.id),
    last_preview = (
        SELECT substr(m.content, 1, 160) FROM messages m
        WHERE m.conversation_id = conversations.id
        ORDER BY m.created_at DESC, m.seq DESC LIMIT 1
    );
INSERT INTO messages_fts(rowid, content, conversation_id, message_id)
SELECT seq, shale_fts_text(content), conversation_id, id FROM messages
WHERE status NOT IN ('pending', 'streaming');
INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES ('rebuild');
";

/// Whether schema version 1 already had `table`.
fn is_initial_table(table: &str) -> bool {
    table != "prompt_templates" && !table.starts_with("knowledge_")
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

/// Copies the readable rows of `table`. Returns `false` when some were skipped.
fn copy_table(
    source: &Connection,
    dest: &Transaction<'_>,
    table: &str,
    source_columns: &[String],
) -> StoreResult<bool> {
    let columns: Vec<String> = table_columns(dest, table)?
        .into_iter()
        .filter(|column| source_columns.contains(column))
        .collect();
    let column_list = columns.join(", ");
    let placeholders = vec!["?"; columns.len()].join(", ");
    // The new database already has its own settings; the user's values win.
    let on_conflict = if table == "app_settings" {
        "REPLACE"
    } else {
        "IGNORE"
    };
    let mut insert = dest.prepare(&format!(
        "INSERT OR {on_conflict} INTO {table} ({column_list}) VALUES ({placeholders})"
    ))?;

    // `NOT INDEXED` keeps damaged indexes out of the query plan.
    let Some(mut select) = readable(source.prepare(&format!(
        "SELECT rowid, {column_list} FROM {table} NOT INDEXED WHERE rowid >= ?1 ORDER BY rowid"
    )))?
    else {
        return Ok(false);
    };
    let mut all_inserted = true;
    let all_read = for_each_readable_row(&mut select, |row| {
        let values = (1..=columns.len())
            .map(|index| row.get_ref(index))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        all_inserted &= insert.execute(params_from_iter(values))? > 0;
        Ok(())
    })?;
    Ok(all_read && all_inserted)
}

/// Calls `on_row` for each readable row, stepping over damaged parts of the table.
///
/// `select` must take the first rowid as its parameter and return rows in rowid
/// order with the rowid in column 0. Returns `false` when anything was skipped.
/// Errors that are not caused by damage, and errors from `on_row`, are returned.
fn for_each_readable_row(
    select: &mut Statement<'_>,
    mut on_row: impl FnMut(&Row<'_>) -> StoreResult<()>,
) -> StoreResult<bool> {
    let mut complete = true;
    let mut from = i64::MIN;
    loop {
        let mut last_read = None;
        {
            let mut rows = select.query([from])?;
            loop {
                let Some(next) = readable(rows.next())? else {
                    break;
                };
                let Some(row) = next else {
                    return Ok(complete);
                };
                // Damaged tree links can lead back to rows that were already read.
                let rowid = match row.get::<_, i64>(0) {
                    Ok(rowid) if rowid >= from && last_read.is_none_or(|last| rowid > last) => {
                        rowid
                    }
                    _ => break,
                };
                on_row(row)?;
                last_read = Some(rowid);
            }
        }
        complete = false;
        // SQLite assigns positive rowids, so skipping can start at zero.
        let unreadable = match last_read {
            Some(i64::MAX) => return Ok(false),
            Some(rowid) => rowid + 1,
            None => from.max(0),
        };
        match first_readable_after(select, unreadable)? {
            Some(rowid) => from = rowid,
            None => return Ok(false),
        }
    }
}

/// Number of rowids after a damaged one that are tried one by one.
const ROWIDS_TRIED_IN_TURN: i64 = 4096;

/// Finds the end of the damaged region that starts at rowid `unreadable`.
///
/// Tries the next [`ROWIDS_TRIED_IN_TURN`] rowids in turn, so that readable rows
/// between two damaged pages are found. Only in a larger region does it probe at
/// doubling distances and then narrow the last gap down, which can miss some.
/// Returns `None` when nothing after `unreadable` is readable.
fn first_readable_after(select: &mut Statement<'_>, unreadable: i64) -> StoreResult<Option<i64>> {
    let mut is_readable = |rowid: i64| -> StoreResult<bool> {
        let mut rows = select.query([rowid])?;
        Ok(readable(rows.next().map(drop))?.is_some())
    };
    let mut damaged = unreadable;
    for _ in 0..ROWIDS_TRIED_IN_TURN {
        let Some(next) = damaged.checked_add(1) else {
            return Ok(None);
        };
        if is_readable(next)? {
            return Ok(Some(next));
        }
        damaged = next;
    }
    let start = damaged;
    let mut distance = 1_i64;
    let mut found = loop {
        let probe = start.saturating_add(distance);
        if is_readable(probe)? {
            break probe;
        }
        if probe == i64::MAX {
            return Ok(None);
        }
        damaged = probe;
        distance = distance.saturating_mul(2);
    };
    while found - damaged > 1 {
        let middle = damaged + (found - damaged) / 2;
        if is_readable(middle)? {
            found = middle;
        } else {
            damaged = middle;
        }
    }
    Ok(Some(found))
}

/// Deletes rows whose contents were damaged without SQLite noticing.
fn drop_undecodable_rows(dest: &Transaction<'_>, check: &RowCheck) -> StoreResult<bool> {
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
    Ok(!undecodable.is_empty())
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
        "UPDATE conversations SET folder_id = NULL
         WHERE folder_id NOT IN (SELECT id FROM folders);
         UPDATE conversations SET active_leaf = NULL
         WHERE active_leaf NOT IN (SELECT id FROM messages);",
    )?;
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
             SET doc_count = 0, chunk_count = 0, last_indexed_at = NULL;",
        )?;
        report.mark_incomplete("knowledge_chunks");
    }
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
        const DERIVED: [&str; 4] = [
            "sqlite_",
            "schema_migrations",
            "messages_fts",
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
                    || ROW_CHECKS.iter().any(|check| check.table == table),
                "`{table}` is lost in a recovery: add it to `ROW_CHECKS`"
            );
        }
    }
}
