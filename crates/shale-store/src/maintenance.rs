//! Background storage maintenance: purging deleted words from the FTS5 indexes,
//! WAL truncation, returning freed pages to the filesystem, and the one-time
//! compaction of databases created before incremental auto-vacuum was enabled.
//!
//! Every connection sets `secure_delete`, so deleting a row overwrites it with
//! zeros. Four steps remain before the content has left the files, and
//! [`StorageMaintenance::run`] does all of them: the FTS5 segments that still
//! hold the deleted words are merged, the changed pages are written from the
//! WAL to the main file, the main file is cut to its new size, and the `-wal`
//! file with the older copies is truncated. Each pass then checks the files and
//! reports what is left in [`MaintenanceReport::remaining`].
//!
//! Interruption is safe at every point. Each step is an ordinary SQLite
//! transaction, so a crash or power loss leaves either the old or the new state.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::db::{MemoryMapPause, Store, sidecar_path, sleep_for_sqlite_retry};
use crate::error::{StoreError, StoreResult};
use crate::integrity::{IntegrityCheckCancel, is_interrupted_store_error, is_locked_store_error};

/// Value of `PRAGMA auto_vacuum` for incremental mode.
const AUTO_VACUUM_INCREMENTAL: i64 = 2;

/// The `busy_timeout` of the writer, as in `PRE_WAL_PRAGMAS`.
const WRITER_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Pages released per `incremental_vacuum` transaction (1 MiB of 4 KiB pages),
/// small enough that a waiting user write is not noticeably delayed.
const VACUUM_BATCH_PAGES: i64 = 256;

/// Argument of `PRAGMA incremental_vacuum` that means "no limit".
const ALL_FREE_PAGES: i64 = 0;

/// Freed pages are kept for reuse until they reach this count or a tenth of the
/// file. The freelist changes with every FTS5 merge, so returning every page at
/// once would only move data around. Freed pages are already zeroed.
const MIN_RECLAIM_PAGES: i64 = 256;

/// FTS5 index pages written per merge step.
const FTS_MERGE_PAGES: i64 = 256;

/// Virtual machine steps between checks for cancellation or a waiting writer.
const PROGRESS_CHECK_STEPS: i32 = 1_000;

/// Free space required beyond the estimated size of the compaction copies.
const COMPACTION_SPACE_MARGIN: u64 = 256 * 1024 * 1024;

/// Largest database that is compacted automatically. The last part of a `VACUUM`
/// cannot be cancelled, and a message sent meanwhile has to wait for it. At this
/// size that takes about a second on an SSD, well within the time the app has to
/// save such a message when the user quits.
const MAX_COMPACTION_BYTES: u64 = 256 * 1024 * 1024;

/// Delay before another attempt after compaction was put off.
const COMPACTION_RETRY_DELAY: Duration = Duration::from_secs(10 * 60);

/// Pause that lets a waiting writer take the connection between two batches.
const WRITER_YIELD: Duration = Duration::from_millis(5);

/// Upper bound of `total_changes` for an FTS5 merge step that found no work.
const FTS_MERGE_IDLE_CHANGES: u64 = 2;

/// What one maintenance pass did about the one-time full compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionOutcome {
    /// The database already uses incremental auto-vacuum, or no attempt is due.
    #[default]
    NotNeeded,
    /// The file was rewritten without free pages or remnants of old deletes.
    Completed,
    /// A user write or shutdown took priority. The database is unchanged.
    Interrupted,
    /// Too little free disk space, or free space could not be determined.
    InsufficientSpace,
    /// The database is larger than the limit for a compaction in the background.
    TooLarge,
}

/// What a maintenance pass found in the files after its work. The default value
/// means that nothing is left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RemainingData {
    /// The database still needs the one-time compaction, so free and partly
    /// filled pages can hold text that earlier versions deleted.
    pub compaction_pending: bool,
    /// An FTS5 index still holds words of deleted rows.
    pub index_purge_pending: bool,
    /// Bytes after the last page of the main file. They can hold deleted text.
    pub excess_bytes: u64,
    /// Unused pages. `secure_delete` has overwritten them with zeros unless
    /// [`Self::compaction_pending`] is set.
    pub free_pages: i64,
    /// Size of the `-wal` file, which can hold older copies of pages.
    pub wal_bytes: u64,
}

/// Summary of one [`StorageMaintenance::run`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MaintenanceReport {
    /// Result of the one-time full compaction.
    pub compaction: CompactionOutcome,
    /// FTS5 indexes from which the words of deleted rows were removed.
    pub purged_fts_indexes: usize,
    /// Pages returned by incremental vacuum.
    pub released_pages: i64,
    /// Whether the `-wal` file was fully written back and truncated.
    pub wal_truncated: bool,
    /// What the check at the end of the pass found, or `None` if the pass ended
    /// before that check.
    pub remaining: Option<RemainingData>,
}

impl MaintenanceReport {
    /// Whether the pass checked the files and found that nothing is left of
    /// deleted data.
    #[must_use]
    pub fn deleted_data_is_gone(&self) -> bool {
        self.remaining == Some(RemainingData::default())
    }
}

/// Why a compaction that is due has not run yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionDelay {
    /// Something was written within the quiet period.
    WaitingForQuiet,
    /// A user write or quitting took priority.
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
enum CompactionSchedule {
    /// Check, and compact if needed, once this instant has passed.
    NotBefore(Instant),
    /// The database is known to use incremental auto-vacuum.
    Finished,
    /// The database is too large. Without auto-vacuum it never gets smaller, so
    /// this session does not check again.
    TooLarge,
}

/// Decides on each periodic call whether the database needs maintenance.
///
/// Calls block on disk I/O and must run on a background thread.
#[derive(Debug)]
pub struct StorageMaintenance {
    compaction: CompactionSchedule,
    /// Set until a pass gets through all of its work, so that work left by an
    /// earlier session or an interrupted pass is found even if the WAL is empty.
    unfinished: bool,
    /// Set until free pages were released once, so that the first pass of a
    /// session also returns the few that earlier passes kept for reuse.
    release_every_page: bool,
    /// Time without writes that is required before a compaction starts.
    compaction_quiet_period: Duration,
    /// Start of the current time without writes.
    quiet_since: Option<Instant>,
    /// Set once the log says what is left, so that it is not repeated every pass.
    reported_leftovers: bool,
    /// Why the log last said that the compaction is delayed, so that the same
    /// reason is not repeated every pass.
    reported_compaction_delay: Option<CompactionDelay>,
    max_compaction_bytes: u64,
    available_space: fn(&Path) -> std::io::Result<u64>,
}

impl Default for StorageMaintenance {
    fn default() -> Self {
        Self::new()
    }
}

impl StorageMaintenance {
    /// Creates a scheduler that inspects the database on its first pass.
    #[must_use]
    pub fn new() -> Self {
        Self {
            compaction: CompactionSchedule::NotBefore(Instant::now()),
            unfinished: true,
            release_every_page: true,
            compaction_quiet_period: Duration::ZERO,
            quiet_since: None,
            reported_leftovers: false,
            reported_compaction_delay: None,
            max_compaction_bytes: MAX_COMPACTION_BYTES,
            available_space: |path| fs4::available_space(path),
        }
    }

    /// Starts the one-time compaction only after passes have found no new
    /// writes for this long. Its last part cannot be cancelled, so it should not
    /// begin while a reply is being saved or the user is working.
    #[must_use]
    pub fn with_compaction_quiet_period(mut self, quiet_period: Duration) -> Self {
        self.compaction_quiet_period = quiet_period;
        self
    }

    /// Runs one maintenance pass.
    ///
    /// Does nothing for in-memory or dropped stores, after cancellation, or
    /// when nothing was written since the last complete pass.
    pub fn run(
        &mut self,
        store: &Weak<Store>,
        cancel: &IntegrityCheckCancel,
    ) -> StoreResult<MaintenanceReport> {
        let mut report = MaintenanceReport::default();
        let Some(store) = store.upgrade() else {
            return Ok(report);
        };
        let Some(path) = store.path() else {
            return Ok(report);
        };
        if cancel.is_cancelled() {
            return Ok(report);
        }

        // Every pass truncates the WAL, so content means a write since then.
        let wal_has_content = wal_bytes(path)? > 0;
        if wal_has_content {
            self.quiet_since = None;
        }
        let quiet_since = *self.quiet_since.get_or_insert_with(Instant::now);
        let compaction_due = matches!(
            self.compaction,
            CompactionSchedule::NotBefore(due) if Instant::now() >= due
        );
        if !wal_has_content && !compaction_due && !self.unfinished {
            return Ok(report);
        }

        self.unfinished = true;
        let mut conn = open_maintenance_connection(path)?;
        let mut memory_map = MemoryMapPause::new(&store, cancel);
        let Some(purged_fts_indexes) = purge_deleted_fts_entries(&store, cancel)? else {
            return Ok(report);
        };
        report.purged_fts_indexes = purged_fts_indexes;

        if compaction_due {
            // Set the retry first so that an error is not retried every pass.
            self.compaction =
                CompactionSchedule::NotBefore(Instant::now() + COMPACTION_RETRY_DELAY);
            if auto_vacuum_mode(&conn)? == AUTO_VACUUM_INCREMENTAL {
                self.compaction = CompactionSchedule::Finished;
            } else if quiet_since.elapsed() < self.compaction_quiet_period {
                self.report_compaction_delay(CompactionDelay::WaitingForQuiet);
                self.compaction = CompactionSchedule::NotBefore(Instant::now());
            } else if !self.compaction_quiet_period.is_zero() && wal_bytes(path)? > 0 {
                // Something was written since the start of this pass, for example
                // by an import that the purge had to wait for.
                self.report_compaction_delay(CompactionDelay::WaitingForQuiet);
                self.quiet_since = None;
                self.compaction = CompactionSchedule::NotBefore(Instant::now());
            } else if database_bytes(&conn)? > self.max_compaction_bytes {
                tracing::info!(
                    max_bytes = self.max_compaction_bytes,
                    "the database is too large to be compacted in the background; text deleted \
                     with earlier versions can remain in the file, and it does not shrink"
                );
                report.compaction = CompactionOutcome::TooLarge;
                self.compaction = CompactionSchedule::TooLarge;
            } else {
                memory_map.pause()?;
                report.compaction = self.compact(&store, path, &mut conn, cancel)?;
                match report.compaction {
                    CompactionOutcome::Completed => {
                        self.compaction = CompactionSchedule::Finished;
                    }
                    CompactionOutcome::Interrupted => {
                        self.report_compaction_delay(CompactionDelay::Cancelled);
                    }
                    _ => {}
                }
            }
        }

        // Without auto-vacuum single pages cannot be returned. The compaction
        // schedule covers such a database instead.
        if matches!(self.compaction, CompactionSchedule::Finished) {
            let min_free_pages = if self.release_every_page {
                1
            } else {
                MIN_RECLAIM_PAGES
            };
            let Some(released_pages) =
                release_free_pages(&store, &mut memory_map, min_free_pages, cancel)?
            else {
                return Ok(report);
            };
            report.released_pages = released_pages;
            self.release_every_page = false;
        }

        if !cancel.is_cancelled() {
            let (wal_truncated, remaining) =
                settle_files(&store, path, &mut conn, &mut memory_map)?;
            report.wal_truncated = wal_truncated;
            report.remaining = Some(remaining);
            self.unfinished = !wal_truncated || remaining.index_purge_pending;
            let has_leftovers = remaining.wal_bytes > 0 || remaining.index_purge_pending;
            if report.deleted_data_is_gone() {
                tracing::debug!("checked the database files: nothing is left of deleted data");
            } else if remaining.excess_bytes > 0 {
                tracing::warn!(
                    ?remaining,
                    "the database file could not be shortened, so deleted text may remain at \
                     its end; trying again after the next write or at the next launch"
                );
            } else if has_leftovers && !self.reported_leftovers {
                tracing::info!(
                    ?remaining,
                    "deleted text may remain in the WAL file or in a search index; trying again \
                     in the next pass"
                );
            } else {
                tracing::debug!(?remaining, "storage maintenance has work left for later");
            }
            self.reported_leftovers = has_leftovers;
        }
        Ok(report)
    }

    /// Logs why the one-time compaction has not run, once until the reason changes.
    fn report_compaction_delay(&mut self, delay: CompactionDelay) {
        if self.reported_compaction_delay.replace(delay) == Some(delay) {
            return;
        }
        let reason = match delay {
            CompactionDelay::WaitingForQuiet => "it waits until nothing is being written",
            CompactionDelay::Cancelled => "it gave way to a write or to quitting",
        };
        tracing::info!(
            reason,
            "database compaction postponed; text deleted with earlier versions can remain in \
             the file until it has run"
        );
    }

    /// Rewrites a database that predates incremental auto-vacuum.
    ///
    /// SQLite can switch modes only with a full `VACUUM`. That also drops the
    /// content that earlier versions left in free and partly filled pages. It
    /// copies index segments byte for byte, so the FTS5 purge has to run first.
    fn compact(
        &self,
        store: &Store,
        path: &Path,
        conn: &mut Connection,
        cancel: &IntegrityCheckCancel,
    ) -> StoreResult<CompactionOutcome> {
        if !self.has_space_for_compaction(path, conn)? {
            return Ok(CompactionOutcome::InsufficientSpace);
        }
        // Holding the writer mutex makes user writes wait instead of failing
        // with SQLITE_BUSY when the busy timeout runs out. A waiting write
        // makes the progress handler abort the VACUUM, which rolls back. That
        // works only while SQLite builds the temporary copy. It does not call
        // the handler while it copies the result to the WAL, so writes and
        // quitting wait for that part. `max_compaction_bytes` keeps it short.
        let vacuum_result = store.with_conn(|_writer| {
            let waiting_writers = Arc::clone(store.waiting_writers());
            let cancel = cancel.clone();
            conn.progress_handler(
                PROGRESS_CHECK_STEPS,
                Some(move || waiting_writers.load(Ordering::SeqCst) > 0 || cancel.is_cancelled()),
            )?;
            // The temporary copy goes to disk: temp_store = MEMORY would hold
            // the whole database in RAM.
            let result = conn.execute_batch(
                "PRAGMA temp_store = FILE;
                 PRAGMA auto_vacuum = INCREMENTAL;
                 VACUUM;",
            );
            conn.progress_handler(0, None::<fn() -> bool>)?;
            Ok(result?)
        });
        match vacuum_result {
            Ok(()) => Ok(CompactionOutcome::Completed),
            Err(err) if is_interrupted_store_error(&err) || is_locked_store_error(&err) => {
                Ok(CompactionOutcome::Interrupted)
            }
            Err(err) if is_disk_full(&err) => Ok(CompactionOutcome::InsufficientSpace),
            Err(err) => Err(err),
        }
    }

    /// Checks free space for the two copies `VACUUM` writes: one in the
    /// temporary directory and one in the `-wal` file. Both directories may be
    /// on the same volume, so the database volume must have room for both.
    fn has_space_for_compaction(&self, path: &Path, conn: &Connection) -> StoreResult<bool> {
        let database_bytes = database_bytes(conn)?;
        let temporary_bytes = database_bytes.saturating_add(COMPACTION_SPACE_MARGIN);
        let combined_bytes = temporary_bytes.saturating_add(database_bytes);

        let database_dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        for (dir, required) in [
            (database_dir.to_path_buf(), combined_bytes),
            (sqlite_temp_dir(), temporary_bytes),
        ] {
            match (self.available_space)(&dir) {
                Ok(available) if available >= required => {}
                Ok(available) => {
                    tracing::info!(
                        available,
                        required,
                        "database compaction postponed: not enough free disk space"
                    );
                    return Ok(false);
                }
                Err(err) => {
                    tracing::info!(
                        error = %err,
                        "database compaction postponed: free disk space is unknown"
                    );
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Opens a separate connection so that aborting maintenance can never abort a
/// user's statement. The short busy timeout keeps a pass from queueing behind
/// other work, because the next pass retries anyway. Without auto-checkpoints,
/// `VACUUM` does not also copy the whole WAL to the main file while writes have
/// to wait. The pass does that at its end, without blocking them.
fn open_maintenance_connection(path: &Path) -> StoreResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch(
        "PRAGMA busy_timeout = 250;
         PRAGMA mmap_size = 0;
         PRAGMA wal_autocheckpoint = 0;
         PRAGMA secure_delete = ON;",
    )?;
    Ok(conn)
}

fn pragma_i64(conn: &Connection, name: &str) -> StoreResult<i64> {
    Ok(conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))?)
}

fn auto_vacuum_mode(conn: &Connection) -> StoreResult<i64> {
    pragma_i64(conn, "auto_vacuum")
}

/// Directory in which SQLite creates temporary files, following the search
/// order of its Unix and Windows backends.
fn sqlite_temp_dir() -> PathBuf {
    #[cfg(unix)]
    {
        ["SQLITE_TMPDIR", "TMPDIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .chain(["/var/tmp", "/usr/tmp", "/tmp"].map(PathBuf::from))
            .find(|dir| dir.is_dir())
            .unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir()
    }
}

/// Lets a blocked writer proceed before maintenance takes the connection again.
fn yield_to_writers(store: &Store) {
    if store.waiting_writers().load(Ordering::SeqCst) > 0 {
        sleep_for_sqlite_retry(WRITER_YIELD, "yield_to_writers");
    }
}

/// Merges the segments of every queued FTS5 index in short transactions, which
/// drops the entries of deleted rows. Returns the number of indexes purged, or
/// `None` if cancelled.
///
/// This is the incremental form of FTS5's `optimize`. The page count is always
/// negative, which means "merge all segments", so segments written between two
/// steps are included. A step without work proves that a single segment is
/// left, and the queue entry is removed in that same transaction, so a delete
/// that happens at the same time is never missed.
fn purge_deleted_fts_entries(
    store: &Store,
    cancel: &IntegrityCheckCancel,
) -> StoreResult<Option<usize>> {
    let queued = store.with_conn(|conn| {
        let mut statement = conn.prepare("SELECT fts_table FROM fts_purge_queue")?;
        let names = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(names)
    })?;

    let mut purged = 0;
    for fts_table in ["messages_fts", "conversations_fts", "knowledge_chunks_fts"] {
        if !queued.iter().any(|name| name == fts_table) {
            continue;
        }
        let merge_sql = format!("INSERT INTO {fts_table}({fts_table}, rank) VALUES('merge', ?1)");
        loop {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let finished = store.with_tx(|tx| {
                let before = tx.total_changes();
                tx.execute(&merge_sql, [-FTS_MERGE_PAGES])?;
                let finished = tx.total_changes() - before < FTS_MERGE_IDLE_CHANGES;
                if finished {
                    tx.execute(
                        "DELETE FROM fts_purge_queue WHERE fts_table = ?1",
                        [fts_table],
                    )?;
                }
                Ok(finished)
            })?;
            if finished {
                purged += 1;
                break;
            }
            yield_to_writers(store);
        }
    }
    Ok(Some(purged))
}

/// Returns freed pages to the filesystem in short transactions, once there are
/// `min_free_pages` or a tenth of the file. Returns the number of pages, or
/// `None` if cancelled.
fn release_free_pages(
    store: &Store,
    memory_map: &mut MemoryMapPause<'_>,
    min_free_pages: i64,
    cancel: &IntegrityCheckCancel,
) -> StoreResult<Option<i64>> {
    let (free_pages, page_count) = store.with_conn(|conn| {
        Ok((
            pragma_i64(conn, "freelist_count")?,
            pragma_i64(conn, "page_count")?,
        ))
    })?;
    let is_enough = free_pages >= min_free_pages || free_pages.saturating_mul(10) >= page_count;
    if free_pages == 0 || !is_enough {
        return Ok(Some(0));
    }
    memory_map.pause()?;

    let mut released = 0;
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let (before, after) = store.with_conn(|conn| {
            let before = pragma_i64(conn, "freelist_count")?;
            incremental_vacuum(conn, VACUUM_BATCH_PAGES)?;
            Ok((before, pragma_i64(conn, "freelist_count")?))
        })?;
        released += (before - after).max(0);
        if after == 0 || after >= before {
            return Ok(Some(released));
        }
        yield_to_writers(store);
    }
}

/// Returns up to `max_pages` free pages, or all with [`ALL_FREE_PAGES`].
fn incremental_vacuum(conn: &Connection, max_pages: i64) -> StoreResult<()> {
    // The pragma frees one page per returned row, so every row has to be read.
    // `execute_batch` would stop after the first.
    let mut statement = conn.prepare(&format!("PRAGMA incremental_vacuum({max_pages})"))?;
    let mut rows = statement.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// Runs one checkpoint. Returns `false` if a reader or writer was in the way.
fn checkpoint(conn: &Connection, mode: &str) -> StoreResult<bool> {
    let sql = format!("PRAGMA wal_checkpoint({mode})");
    let result: rusqlite::Result<i64> = conn.query_row(&sql, [], |row| row.get(0));
    match result.map_err(StoreError::from) {
        Ok(busy) => Ok(busy == 0),
        Err(err) if is_locked_store_error(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Writes the WAL back, truncates it, cuts the main file to its real size, and
/// then looks at the files to find out what is left. Also returns whether the
/// WAL was truncated.
///
/// SQLite does not report when the main file could not be shortened, and it does
/// not try again by itself. An end that is too long, from this pass or an earlier
/// session, therefore needs [`commit_shortened_database`]. Only SQLite itself
/// ever shortens the file, under its own locks.
fn settle_files(
    store: &Store,
    path: &Path,
    conn: &mut Connection,
    memory_map: &mut MemoryMapPause<'_>,
) -> StoreResult<(bool, RemainingData)> {
    if excess_bytes(conn, path)? > 0 {
        memory_map.pause()?;
    }
    // `TRUNCATE` blocks writers while it copies, so a `PASSIVE` checkpoint,
    // which does not, copies most of the content first.
    let copied = checkpoint(conn, "PASSIVE")?;
    // Holding the writer mutex keeps the files still while they are checked.
    store.with_conn(|writer| {
        // By the writer itself, because a checkpoint of another connection looks to sync
        // like a change of the data, and it would then read the whole history again.
        writer.busy_timeout(Duration::from_millis(250))?;
        let truncated = copied.then(|| checkpoint(writer, "TRUNCATE")).transpose();
        writer.busy_timeout(WRITER_BUSY_TIMEOUT)?;
        let mut wal_truncated = truncated?.unwrap_or(false);
        if wal_truncated && excess_bytes(conn, path)? > 0 && commit_shortened_database(conn)? {
            wal_truncated = checkpoint(conn, "TRUNCATE")?;
        }
        Ok((wal_truncated, measure_remaining(conn, path)?))
    })
}

/// Bytes of the main file beyond the last page of the database.
fn excess_bytes(conn: &Connection, path: &Path) -> StoreResult<u64> {
    let file_bytes = std::fs::metadata(path)?.len();
    Ok(file_bytes.saturating_sub(database_bytes(conn)?))
}

/// Size of the database according to its header.
fn database_bytes(conn: &Connection) -> StoreResult<u64> {
    let page_count: u64 = pragma_i64(conn, "page_count")?.try_into().unwrap_or(0);
    let page_size: u64 = pragma_i64(conn, "page_size")?.try_into().unwrap_or(0);
    Ok(page_count.saturating_mul(page_size))
}

/// Commits a transaction that shortens the database without changing any data,
/// so that the next checkpoint cuts off what follows the last page. Returns
/// `false` if the database was locked or does not use incremental auto-vacuum.
///
/// An ordinary commit is not enough. Once the WAL is empty, SQLite takes the
/// page count for the next commit from the size of the file, including the end
/// that should go. Only a vacuum sets it from the database header. A vacuum
/// needs a free page, so a row that is larger than a page is added to the queue
/// table and deleted again in the same transaction.
fn commit_shortened_database(conn: &mut Connection) -> StoreResult<bool> {
    if auto_vacuum_mode(conn)? != AUTO_VACUUM_INCREMENTAL {
        return Ok(false);
    }
    let mut commit = || -> StoreResult<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let filler_bytes = 2 * pragma_i64(&tx, "page_size")?;
        tx.execute(
            "INSERT INTO fts_purge_queue(fts_table) VALUES (zeroblob(?1))",
            [filler_bytes],
        )?;
        tx.execute(
            "DELETE FROM fts_purge_queue WHERE typeof(fts_table) = 'blob'",
            [],
        )?;
        incremental_vacuum(&tx, ALL_FREE_PAGES)?;
        Ok(tx.commit()?)
    };
    match commit() {
        Ok(()) => Ok(true),
        Err(err) if is_locked_store_error(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

fn measure_remaining(conn: &Connection, path: &Path) -> StoreResult<RemainingData> {
    Ok(RemainingData {
        compaction_pending: auto_vacuum_mode(conn)? != AUTO_VACUUM_INCREMENTAL,
        index_purge_pending: conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM fts_purge_queue)",
            [],
            |row| row.get(0),
        )?,
        excess_bytes: excess_bytes(conn, path)?,
        free_pages: pragma_i64(conn, "freelist_count")?,
        wal_bytes: wal_bytes(path)?,
    })
}

/// Size of the `-wal` file, or `0` if there is none.
fn wal_bytes(path: &Path) -> StoreResult<u64> {
    match std::fs::metadata(sidecar_path(path, "-wal")) {
        Ok(metadata) => Ok(metadata.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

fn is_disk_full(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if ffi_err.code == rusqlite::ErrorCode::DiskFull
    )
}

#[cfg(test)]
mod tests {
    use shale_core::{Conversation, Message, SecretStore};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::db::WaitingWriter;
    use crate::secrets::MemorySecretStore;

    /// Opens a store on a database that was created without auto-vacuum, as
    /// every Shale version before schema V18 did.
    fn open_store_without_auto_vacuum() -> (TempDir, Arc<Store>) {
        let dir = tempdir().expect("create tempdir");
        let path = dir.path().join("legacy.db");
        Connection::open(&path)
            .and_then(|conn| conn.execute_batch("CREATE TABLE placeholder (id INTEGER);"))
            .expect("create database without auto-vacuum");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open(&path, secrets).expect("open store"));

        let conversation = Conversation::new("Kept chat");
        store
            .create_conversation(&conversation)
            .expect("create conversation");
        let messages: Vec<Message> = (0..200)
            .map(|i| Message::user(conversation.id, None, format!("kept message number {i}")))
            .collect();
        store.insert_messages(&messages).expect("insert messages");
        (dir, store)
    }

    fn auto_vacuum_on_disk(store: &Store) -> i64 {
        let conn = Connection::open(store.path().expect("file-backed store")).expect("open");
        auto_vacuum_mode(&conn).expect("read auto_vacuum")
    }

    #[test]
    fn compaction_gives_way_to_a_waiting_writer_and_is_retried() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let weak = Arc::downgrade(&store);
        let cancel = IntegrityCheckCancel::new();
        let mut maintenance = StorageMaintenance::new();
        maintenance.available_space = |_| Ok(u64::MAX);

        let waiting = WaitingWriter::register(store.waiting_writers());
        let report = maintenance.run(&weak, &cancel).expect("interrupted pass");
        assert_eq!(report.compaction, CompactionOutcome::Interrupted);
        assert_eq!(
            maintenance.reported_compaction_delay,
            Some(CompactionDelay::Cancelled),
            "the log must say that the compaction was cancelled"
        );
        assert_eq!(auto_vacuum_on_disk(&store), 0, "database must be unchanged");
        crate::integrity::quick_check_store(&store).expect("database stays healthy");
        drop(waiting);

        let report = maintenance.run(&weak, &cancel).expect("pass before retry");
        assert_eq!(
            report.compaction,
            CompactionOutcome::NotNeeded,
            "the retry must wait for its delay"
        );

        maintenance.compaction = CompactionSchedule::NotBefore(Instant::now());
        let report = maintenance.run(&weak, &cancel).expect("retried pass");
        assert_eq!(report.compaction, CompactionOutcome::Completed);
        assert_eq!(auto_vacuum_on_disk(&store), AUTO_VACUUM_INCREMENTAL);
        crate::integrity::quick_check_store(&store).expect("database stays healthy");
    }

    #[test]
    fn compaction_is_skipped_when_disk_space_is_short_or_unknown() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let weak = Arc::downgrade(&store);
        let probes: [fn(&Path) -> std::io::Result<u64>; 2] = [
            |_| Ok(COMPACTION_SPACE_MARGIN),
            |_| Err(std::io::Error::other("no free space information")),
        ];
        for available_space in probes {
            let mut maintenance = StorageMaintenance::new();
            maintenance.available_space = available_space;
            let report = maintenance
                .run(&weak, &IntegrityCheckCancel::new())
                .expect("maintenance pass");
            assert_eq!(report.compaction, CompactionOutcome::InsufficientSpace);
            assert!(report.wal_truncated, "the WAL is truncated regardless");
            assert!(
                report.remaining.is_some_and(|left| left.compaction_pending)
                    && !report.deleted_data_is_gone(),
                "old remnants may still be there: {report:?}"
            );
            assert_eq!(auto_vacuum_on_disk(&store), 0);
        }
    }

    #[test]
    fn large_database_is_not_compacted_but_new_deletes_are_still_purged() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let weak = Arc::downgrade(&store);
        let cancel = IntegrityCheckCancel::new();
        let mut maintenance = StorageMaintenance::new();
        maintenance.available_space = |_| Ok(u64::MAX);
        maintenance.max_compaction_bytes = 64 * 1024;

        let report = maintenance.run(&weak, &cancel).expect("first pass");
        assert_eq!(report.compaction, CompactionOutcome::TooLarge);
        assert!(
            report.remaining.is_some_and(|left| left.compaction_pending),
            "old remnants may still be there: {report:?}"
        );
        assert_eq!(auto_vacuum_on_disk(&store), 0);

        let secret = Conversation::new("Secret chat");
        store.create_conversation(&secret).expect("create chat");
        store
            .insert_message(&Message::user(secret.id, None, "xsecretword".repeat(3)))
            .expect("insert message");
        store.delete_conversation(secret.id).expect("delete chat");
        let report = maintenance
            .run(&weak, &cancel)
            .expect("pass after a delete");
        assert_eq!(
            report.compaction,
            CompactionOutcome::NotNeeded,
            "one check per session is enough"
        );
        assert!(report.wal_truncated);
        assert!(!report.remaining.expect("files checked").index_purge_pending);
        let bytes = std::fs::read(store.path().expect("path")).expect("read database");
        assert!(
            !bytes.windows(11).any(|window| window == b"xsecretword"),
            "deleted text must be overwritten in a large database too"
        );
    }

    #[test]
    fn compaction_leaves_the_checkpoint_to_the_end_of_the_pass() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let path = store.path().expect("file-backed store");
        let mut conn = open_maintenance_connection(path).expect("open connection");
        assert!(checkpoint(&conn, "TRUNCATE").expect("checkpoint"));
        let main_file = std::fs::read(path).expect("read main file");
        let mut maintenance = StorageMaintenance::new();
        maintenance.available_space = |_| Ok(u64::MAX);
        let outcome = maintenance
            .compact(&store, path, &mut conn, &IntegrityCheckCancel::new())
            .expect("compact");
        assert_eq!(outcome, CompactionOutcome::Completed);
        assert!(wal_bytes(path).expect("WAL size") > 0);
        assert!(
            std::fs::read(path).expect("read main file") == main_file,
            "copying the WAL back must not happen while writes wait for the compaction"
        );
    }

    #[test]
    fn compaction_waits_until_nothing_was_written_for_the_quiet_period() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let weak = Arc::downgrade(&store);
        let cancel = IntegrityCheckCancel::new();
        let quiet_period = Duration::from_secs(120);
        let mut maintenance = StorageMaintenance::new().with_compaction_quiet_period(quiet_period);
        maintenance.available_space = |_| Ok(u64::MAX);

        let report = maintenance.run(&weak, &cancel).expect("first pass");
        assert_eq!(report.compaction, CompactionOutcome::NotNeeded);
        assert_eq!(
            maintenance.reported_compaction_delay,
            Some(CompactionDelay::WaitingForQuiet),
            "the log must say that the compaction waits"
        );
        assert_eq!(auto_vacuum_on_disk(&store), 0);

        let before_write = Instant::now();
        store.set_setting("test.key", "value").expect("write");
        let report = maintenance.run(&weak, &cancel).expect("pass after a write");
        assert_eq!(report.compaction, CompactionOutcome::NotNeeded);
        assert!(
            maintenance.quiet_since >= Some(before_write),
            "a write must restart the quiet period"
        );

        // Shorten the period instead of waiting for it.
        maintenance.compaction_quiet_period = Duration::from_millis(1);
        std::thread::sleep(Duration::from_millis(5));
        let report = maintenance.run(&weak, &cancel).expect("quiet pass");
        assert_eq!(report.compaction, CompactionOutcome::Completed);
        assert!(report.deleted_data_is_gone(), "{report:?}");
    }

    #[test]
    fn blocked_store_writes_are_counted_as_waiting() {
        let (_dir, store) = open_store_without_auto_vacuum();
        let writer = store
            .with_conn(|_conn| {
                let blocked_store = Arc::clone(&store);
                let writer =
                    std::thread::spawn(move || blocked_store.set_setting("test.key", "value"));
                let deadline = Instant::now() + Duration::from_secs(10);
                while store.waiting_writers().load(Ordering::SeqCst) == 0 {
                    assert!(Instant::now() < deadline, "writer was never counted");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(writer)
            })
            .expect("hold writer connection");
        writer.join().expect("join writer").expect("write succeeds");
        assert_eq!(store.waiting_writers().load(Ordering::SeqCst), 0);
    }
}
