//! SQLite structural integrity checking, WAL checkpointing, non-destructive
//! index/FTS5 repair, and SQLite error classification.
//!
//! Integrity scans (`PRAGMA quick_check(1)`) run on a dedicated read-only
//! SQLite connection so background maintenance never holds [`Store`]'s primary
//! connection mutex and can be interrupted cleanly during shutdown via
//! [`IntegrityCheckCancel`].

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

pub use crate::attachments::{
    AttachmentBlobAuditReport, AttachmentBlobGcReport, audit_attachment_blobs,
    audit_attachment_blobs_readonly_path, gc_attachment_blobs,
};
use crate::db::Store;
use crate::error::{StoreError, StoreResult};

/// Summary returned by [`checkpoint_store_wal`] after running
/// `PRAGMA wal_checkpoint(TRUNCATE)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointReport {
    /// Non-zero if another database reader prevented full checkpointing.
    pub busy: i64,
    /// Number of modified frames in the WAL log.
    pub log_frames: i64,
    /// Number of WAL frames written back into the main database file.
    pub checkpointed_frames: i64,
}

/// Flushes and truncates the SQLite WAL file (`PRAGMA wal_checkpoint(TRUNCATE)`)
/// so a clean application exit leaves no uncheckpointed WAL frames on disk.
///
/// For in-memory stores this is a no-op returning zeroed counts.
pub fn checkpoint_store_wal(store: &Store) -> StoreResult<WalCheckpointReport> {
    if store.path().is_none() {
        return Ok(WalCheckpointReport {
            busy: 0,
            log_frames: 0,
            checkpointed_frames: 0,
        });
    }
    store.with_conn(|conn| {
        let (busy, log_frames, checkpointed_frames) =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        Ok(WalCheckpointReport {
            busy,
            log_frames,
            checkpointed_frames,
        })
    })
}

/// Setting key storing the Unix timestamp (seconds) of the last successful
/// background `PRAGMA quick_check(1)` run.
pub const LAST_INTEGRITY_CHECK_SETTING_KEY: &str = "maintenance.last_quick_check_unix";

/// Default throttle interval between background `PRAGMA quick_check(1)` runs (7 days).
pub const DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;

/// Outcome of a throttled background SQLite integrity check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntegrityCheckOutcome {
    /// Skipped because the store is in-memory or a recent check already succeeded
    /// within the throttle interval.
    Skipped,
    /// `PRAGMA quick_check(1)` reported `"ok"`.
    Healthy,
    /// `PRAGMA quick_check(1)` reported a non-fatal finding that was repaired in
    /// place via `REINDEX` / FTS5 `rebuild` and then passed `quick_check`.
    Repaired { initial_finding: String },
    /// `PRAGMA quick_check(1)` reported an issue that persisted even after
    /// non-destructive `REINDEX` / FTS5 `rebuild`. The database is left intact so
    /// the user can decide how to back up or recover their data.
    NeedsUserAttention { detail: String },
}

/// Cooperative cancellation handle for background SQLite integrity checks and
/// maintenance operations (including manual `VACUUM`).
///
/// Calling [`Self::cancel`] prevents subsequent steps from starting and
/// immediately invokes `sqlite3_interrupt` on every active registered SQLite
/// connection so shutdown or user cancellation never blocks on a long scan or
/// compaction.
#[derive(Clone, Default)]
pub struct IntegrityCheckCancel {
    inner: Arc<Mutex<IntegrityCheckCancelState>>,
}

#[derive(Default)]
struct IntegrityCheckCancelState {
    cancelled: bool,
    next_id: u64,
    interrupt_handles: Vec<(u64, rusqlite::InterruptHandle)>,
}

impl IntegrityCheckCancel {
    /// Creates a new uncancelled handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation and immediately interrupts every in-flight SQLite
    /// query registered with this handle.
    pub fn cancel(&self) {
        let handles = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.cancelled = true;
            std::mem::take(&mut state.interrupt_handles)
        };
        for (_id, handle) in handles {
            handle.interrupt();
        }
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
    }

    /// Registers `handle` for `sqlite3_interrupt` on [`Self::cancel`] and returns
    /// an RAII guard that removes it on drop. Returns `None` (after interrupting
    /// `handle`) if cancellation was already requested.
    pub(crate) fn register_interrupt_guard(
        &self,
        handle: rusqlite::InterruptHandle,
    ) -> Option<InterruptClearGuard<'_>> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.cancelled {
            drop(state);
            handle.interrupt();
            return None;
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.interrupt_handles.push((id, handle));
        Some(InterruptClearGuard { cancel: self, id })
    }

    fn clear_interrupt(&self, id: u64) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .interrupt_handles
            .retain(|(entry_id, _)| *entry_id != id);
    }
}

pub(crate) struct InterruptClearGuard<'a> {
    cancel: &'a IntegrityCheckCancel,
    id: u64,
}

impl Drop for InterruptClearGuard<'_> {
    fn drop(&mut self) {
        self.cancel.clear_interrupt(self.id);
    }
}

/// Executes `PRAGMA quick_check(1)` on a dedicated read-only SQLite connection
/// (`SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`, `PRAGMA busy_timeout = 5000`)
/// so background scans never hold [`Store`]'s primary connection mutex.
///
/// When `cancel` is supplied, its interrupt handle is wired to the read-only
/// connection's `sqlite3_interrupt` handle so shutdown can abort an in-flight
/// scan immediately.
pub fn quick_check_readonly_path(
    path: &Path,
    cancel: Option<&IntegrityCheckCancel>,
) -> StoreResult<()> {
    if cancel.is_some_and(IntegrityCheckCancel::is_cancelled) {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            Some("integrity check cancelled".to_owned()),
        )));
    }

    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;

    let _clear_guard = if let Some(cancel) = cancel {
        let Some(guard) = cancel.register_interrupt_guard(conn.get_interrupt_handle()) else {
            return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                Some("integrity check cancelled".to_owned()),
            )));
        };
        Some(guard)
    } else {
        None
    };

    let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if status.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(StoreError::corrupt("sqlite_quick_check", status))
    }
}

/// Executes a SQLite structural integrity check (`PRAGMA quick_check(1)`).
///
/// For file-backed stores this opens a separate read-only SQLite connection so
/// [`Store`]'s primary connection mutex is never held during the scan. For
/// in-memory stores it runs on the store's connection directly.
///
/// Note that `PRAGMA quick_check(1)` still scans every page of the database;
/// call this from a background worker rather than synchronously on startup.
pub fn quick_check_store(store: &Store) -> StoreResult<()> {
    if let Some(path) = store.path() {
        return quick_check_readonly_path(path, None);
    }
    store.with_read_conn(|conn| {
        let status: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        if status.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(StoreError::corrupt("sqlite_quick_check", status))
        }
    })
}

/// Attempts non-destructive in-place repair of SQLite B-tree and FTS5 indexes.
///
/// Runs `REINDEX` and rebuilds known FTS5 virtual tables (`messages_fts`,
/// `conversations_fts`, `knowledge_chunks_fts`) when present. Never deletes or quarantines user data.
pub fn repair_store_indexes(store: &Store) -> StoreResult<()> {
    store.with_conn(|conn| {
        conn.execute_batch("REINDEX;")?;

        for fts_table in ["messages_fts", "conversations_fts", "knowledge_chunks_fts"] {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [fts_table],
                |row| row.get(0),
            )?;
            if exists {
                let sql = format!("INSERT INTO {fts_table}({fts_table}) VALUES('rebuild');");
                conn.execute_batch(&sql)?;
            }
        }

        Ok(())
    })
}

fn should_skip_integrity_check(
    store: &Store,
    now_unix_secs: i64,
    min_interval_secs: i64,
) -> StoreResult<bool> {
    if min_interval_secs > 0
        && let Some(raw) = store.get_setting(LAST_INTEGRITY_CHECK_SETTING_KEY)?
        && let Ok(last_ts) = raw.trim().parse::<i64>()
        && now_unix_secs >= last_ts
        && now_unix_secs.saturating_sub(last_ts) < min_interval_secs
    {
        return Ok(true);
    }
    Ok(false)
}

/// Runs a throttled `PRAGMA quick_check(1)` off the startup path using a
/// separate read-only SQLite connection, attempting non-destructive
/// [`repair_store_indexes`] before reporting an unresolved issue.
///
/// Never quarantines or moves the database file. Transient lock/busy errors
/// (`SQLITE_BUSY` / `SQLITE_LOCKED`) are returned as `Err(...)` without updating
/// the throttle timestamp or reporting corruption.
pub fn run_throttled_integrity_check(
    store: &Store,
    now_unix_secs: i64,
    min_interval_secs: i64,
) -> StoreResult<IntegrityCheckOutcome> {
    let Some(path) = store.path() else {
        return Ok(IntegrityCheckOutcome::Skipped);
    };

    if should_skip_integrity_check(store, now_unix_secs, min_interval_secs)? {
        return Ok(IntegrityCheckOutcome::Skipped);
    }

    match quick_check_readonly_path(path, None) {
        Ok(()) => {
            let _ = store.set_setting(LAST_INTEGRITY_CHECK_SETTING_KEY, &now_unix_secs.to_string());
            Ok(IntegrityCheckOutcome::Healthy)
        }
        Err(err) if is_locked_store_error(&err) => Err(err),
        Err(initial_err) => {
            let initial_finding = initial_err.to_string();
            match repair_store_indexes(store) {
                Ok(()) => match quick_check_readonly_path(path, None) {
                    Ok(()) => {
                        let _ = store.set_setting(
                            LAST_INTEGRITY_CHECK_SETTING_KEY,
                            &now_unix_secs.to_string(),
                        );
                        Ok(IntegrityCheckOutcome::Repaired { initial_finding })
                    }
                    Err(err) if is_locked_store_error(&err) => Err(err),
                    Err(after_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                        detail: format!(
                            "{initial_finding}; still failing after index rebuild ({after_err})"
                        ),
                    }),
                },
                Err(err) if is_locked_store_error(&err) => Err(err),
                Err(repair_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                    detail: format!(
                        "{initial_finding}; automatic index repair failed ({repair_err})"
                    ),
                }),
            }
        }
    }
}

/// Runs a cancellable, throttled `PRAGMA quick_check(1)` using a [`Weak<Store>`]
/// so background maintenance never holds a strong [`Arc<Store>`] during shutdown
/// drain and never holds `Store`'s primary connection mutex while scanning.
///
/// Returns [`IntegrityCheckOutcome::Skipped`] if the store has already been
/// dropped, if `cancel` is triggered before or during the scan, if the store is
/// in-memory, or if a recent check succeeded within `min_interval_secs`.
pub fn run_throttled_integrity_check_weak(
    store: &Weak<Store>,
    now_unix_secs: i64,
    min_interval_secs: i64,
    cancel: &IntegrityCheckCancel,
) -> StoreResult<IntegrityCheckOutcome> {
    if cancel.is_cancelled() {
        return Ok(IntegrityCheckOutcome::Skipped);
    }

    // Upgrade only briefly to inspect path + throttle setting, then drop the
    // strong Arc before running the potentially slow read-only quick_check.
    let db_path = {
        let Some(strong) = store.upgrade() else {
            return Ok(IntegrityCheckOutcome::Skipped);
        };
        let Some(path) = strong.path() else {
            return Ok(IntegrityCheckOutcome::Skipped);
        };
        if should_skip_integrity_check(&strong, now_unix_secs, min_interval_secs)? {
            return Ok(IntegrityCheckOutcome::Skipped);
        }
        path.to_path_buf()
    };

    match quick_check_readonly_path(&db_path, Some(cancel)) {
        Ok(()) => {
            if cancel.is_cancelled() {
                return Ok(IntegrityCheckOutcome::Skipped);
            }
            if let Some(strong) = store.upgrade() {
                let _ = strong
                    .set_setting(LAST_INTEGRITY_CHECK_SETTING_KEY, &now_unix_secs.to_string());
            }
            Ok(IntegrityCheckOutcome::Healthy)
        }
        Err(err) if is_interrupted_store_error(&err) || cancel.is_cancelled() => {
            Ok(IntegrityCheckOutcome::Skipped)
        }
        Err(err) if is_locked_store_error(&err) => Err(err),
        Err(initial_err) => {
            let initial_finding = initial_err.to_string();
            if cancel.is_cancelled() {
                return Ok(IntegrityCheckOutcome::Skipped);
            }
            let repair_result = {
                let Some(strong) = store.upgrade() else {
                    return Ok(IntegrityCheckOutcome::Skipped);
                };
                repair_store_indexes(&strong)
            };
            match repair_result {
                Ok(()) => match quick_check_readonly_path(&db_path, Some(cancel)) {
                    Ok(()) => {
                        if !cancel.is_cancelled()
                            && let Some(strong) = store.upgrade()
                        {
                            let _ = strong.set_setting(
                                LAST_INTEGRITY_CHECK_SETTING_KEY,
                                &now_unix_secs.to_string(),
                            );
                        }
                        Ok(IntegrityCheckOutcome::Repaired { initial_finding })
                    }
                    Err(err) if is_interrupted_store_error(&err) || cancel.is_cancelled() => {
                        Ok(IntegrityCheckOutcome::Skipped)
                    }
                    Err(err) if is_locked_store_error(&err) => Err(err),
                    Err(after_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                        detail: format!(
                            "{initial_finding}; still failing after index rebuild ({after_err})"
                        ),
                    }),
                },
                Err(err) if is_interrupted_store_error(&err) || cancel.is_cancelled() => {
                    Ok(IntegrityCheckOutcome::Skipped)
                }
                Err(err) if is_locked_store_error(&err) => Err(err),
                Err(repair_err) => Ok(IntegrityCheckOutcome::NeedsUserAttention {
                    detail: format!(
                        "{initial_finding}; automatic index repair failed ({repair_err})"
                    ),
                }),
            }
        }
    }
}

/// Returns `true` when `err` indicates genuine on-disk SQLite corruption or a
/// non-SQLite file (`SQLITE_CORRUPT` or `SQLITE_NOTADB`).
///
/// Domain-level decoding errors ([`StoreError::Corrupt`]), transient lock/busy
/// errors (`SQLITE_BUSY` / `SQLITE_LOCKED`), schema version mismatches, and I/O
/// errors return `false` so they never trigger destructive quarantine of the
/// database.
#[must_use]
pub fn is_corrupt_store_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            )
    )
}

/// Returns `true` when `err` indicates the SQLite file is locked/busy (`SQLITE_BUSY` /
/// `SQLITE_LOCKED`), which should be surfaced as an actionable error rather than quarantined.
#[must_use]
pub fn is_locked_store_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// Returns `true` when `err` indicates an interrupted SQLite query
/// (`SQLITE_INTERRUPT`), such as a background `PRAGMA quick_check(1)` aborted
/// during application shutdown.
#[must_use]
pub fn is_interrupted_store_error(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Sqlite(rusqlite::Error::SqliteFailure(ffi_err, _))
            if ffi_err.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

#[cfg(test)]
mod integrity_tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

    use shale_core::{Conversation, Message, SecretStore};
    use tempfile::tempdir;

    use super::{Store, quick_check_store};
    use crate::secrets::MemorySecretStore;

    #[test]
    fn quick_check_store_uses_separate_readonly_connection_without_locking_store_mutex() {
        let dir = tempdir().expect("create tempdir");
        let db_path = dir.path().join("concurrent.db");
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let store = Arc::new(Store::open(&db_path, secrets).expect("open file store"));

        let conv = Conversation::new("Concurrent Access");
        store.create_conversation(&conv).expect("create conv");
        let msg = Message::user(conv.id, None, "hello while quick_check runs");
        store.insert_message(&msg).expect("insert msg");

        // Hold Store's primary Mutex<Connection> on a background thread while the
        // main thread runs quick_check_store(&store). If quick_check_store touched
        // Store's primary mutex, this would deadlock on the release barrier.
        let lock_acquired = Arc::new(Barrier::new(2));
        let release_lock = Arc::new(Barrier::new(2));
        let holder_store = Arc::clone(&store);
        let holder_acquired = Arc::clone(&lock_acquired);
        let holder_release = Arc::clone(&release_lock);

        let holder = thread::spawn(move || {
            holder_store
                .with_conn(|_conn| {
                    holder_acquired.wait();
                    holder_release.wait();
                    Ok(())
                })
                .expect("hold store mutex");
        });

        lock_acquired.wait();
        quick_check_store(&store)
            .expect("read-only quick_check must succeed while Store.conn is held");
        release_lock.wait();
        holder.join().expect("holder thread joined");
    }

    #[test]
    fn reexports_from_crate_root_and_secrets_match_integrity_module() {
        assert_eq!(
            crate::LAST_INTEGRITY_CHECK_SETTING_KEY,
            super::LAST_INTEGRITY_CHECK_SETTING_KEY
        );
        assert_eq!(
            crate::secrets::LAST_INTEGRITY_CHECK_SETTING_KEY,
            super::LAST_INTEGRITY_CHECK_SETTING_KEY
        );
        assert_eq!(
            crate::DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
            super::DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS
        );
        assert_eq!(
            crate::secrets::DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS,
            super::DEFAULT_INTEGRITY_CHECK_INTERVAL_SECS
        );
    }
}
