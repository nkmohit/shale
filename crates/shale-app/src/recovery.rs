//! Recovery of a damaged database during startup.
//!
//! The damaged files are never edited or deleted. Readable rows are copied into a
//! new database first, and only when that is complete are the damaged files
//! renamed and the new database put in their place.
//!
//! One process at a time does this ([`StartupLock`]), and a crash between the
//! renames is repaired at the next start (`exchange`).

mod exchange;
mod startup_lock;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use chrono::Utc;
use serde_json::{Value, json};
use shale_store::{
    MemorySecretStore, MissingRows, SalvageReport, Store, StoreError, StoreResult,
    checkpoint_store_wal, salvage_database,
};

use crate::cli::{append_path_suffix, startup_notice_is_acknowledged};
use exchange::{Exchange, ExchangeError, ExchangeOutcome, WorkDir};
pub(crate) use startup_lock::{StartupLock, StartupLockError};

/// What to do when not every old conversation and message can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryLoss {
    /// Fail with [`DamagedDatabaseError`] and leave all files in place.
    AskFirst,
    /// Continue with whatever was recovered.
    Accepted,
}

/// The database is damaged and not all of its chat history could be recovered.
///
/// Nothing was moved or changed. Continuing means starting without the missing
/// part, which is the user's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedDatabaseError {
    pub path: PathBuf,
    /// Diagnostic reason returned by SQLite / storage verification.
    pub reason: String,
    /// Set when there is no database at `path`, only the damaged original that an
    /// earlier recovery kept.
    pub kept_original: Option<PathBuf>,
    /// What a recovery would keep. `None` if there was nothing to read.
    pub salvage: Option<SalvageReport>,
}

impl DamagedDatabaseError {
    /// The report, if a part of the chat history can be kept.
    #[must_use]
    pub fn readable_part(&self) -> Option<&SalvageReport> {
        self.salvage
            .as_ref()
            .filter(|report| !report.history_lost())
    }
}

/// Says how much of the chat history could not be read, or `None` if nothing is
/// missing.
fn describe_missing_history(report: &SalvageReport) -> Option<String> {
    let describe = |missing: MissingRows, singular: &str, plural: &str, total: Option<u64>| {
        let known = missing.known;
        match (known, missing.maybe_more, total) {
            (0, false, _) => None,
            (0, true, _) => Some(format!("an unknown number of {plural}")),
            (_, true, _) => Some(format!(
                "at least {}",
                shale_ui::theme::count_label(known, singular, plural)
            )),
            (_, false, Some(total)) => Some(format!(
                "{} of {}",
                shale_ui::theme::format_number(known),
                shale_ui::theme::count_label(total, singular, plural)
            )),
            (_, false, None) => Some(shale_ui::theme::count_label(known, singular, plural)),
        }
    };
    let messages = describe(
        report.missing_messages,
        "message",
        "messages",
        Some(
            report
                .messages
                .saturating_add(report.missing_messages.known),
        ),
    );
    let conversations = describe(
        report.missing_conversations,
        "conversation title",
        "conversation titles",
        None,
    );
    let missing: Vec<String> = messages.into_iter().chain(conversations).collect();
    if missing.is_empty() {
        return None;
    }
    let untitled = if report.missing_conversations.is_none() {
        ""
    } else {
        " Messages without their conversation are kept under the title \"Recovered conversation\"."
    };
    Some(format!(
        "Could not be read: {}.{untitled}",
        missing.join(" and ")
    ))
}

impl fmt::Display for DamagedDatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(kept_original) = &self.kept_original {
            return write!(
                f,
                "there is no chat history at `{}` ({}), but a damaged database from an earlier recovery is at `{}`. To try to recover it, quit, rename it and any files with the same name plus `-wal` or `-journal` back to `{}`, and start Shale again",
                self.path.display(),
                self.reason,
                kept_original.display(),
                self.path.display()
            );
        }
        if let Some(report) = self.readable_part() {
            return write!(
                f,
                "the database at `{path}` is damaged ({}). Shale can recover {} and {}, but not everything. {} Nothing was moved or changed. If you continue, Shale starts with the recovered chats and keeps the damaged file in the same folder as `{path}.corrupt.<time>`. Otherwise restore a backup with `--restore-db <backup>`, or launch with `--db <other-path>`",
                self.reason,
                shale_ui::theme::count_label(report.conversations, "conversation", "conversations"),
                shale_ui::theme::count_label(report.messages, "message", "messages"),
                describe_missing_history(report).unwrap_or_default(),
                path = self.path.display(),
            );
        }
        write!(
            f,
            "database at `{}` is damaged ({}) and its chat history could not be recovered. Nothing was moved or changed. Restore a backup with `--restore-db <backup>`, or launch with `--db <other-path>`",
            self.path.display(),
            self.reason
        )
    }
}

impl std::error::Error for DamagedDatabaseError {}

/// Details recorded when a damaged database was replaced during startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbRecoveryNotice {
    /// Original database path that failed integrity verification.
    pub original_path: PathBuf,
    /// Timestamped quarantine path where the damaged file was moved.
    pub quarantine_path: PathBuf,
    /// Text file next to it with the same details as this notice.
    pub report_path: PathBuf,
    /// Diagnostic reason returned by SQLite / storage verification.
    pub reason: String,
    /// What the new database contains.
    pub salvage: SalvageReport,
}

impl DbRecoveryNotice {
    /// Formats a user-facing notification message describing the recovery.
    #[must_use]
    pub fn notification_message(&self) -> String {
        let mut incomplete = describe_missing_history(&self.salvage)
            .map(|missing| format!(" {missing}"))
            .unwrap_or_default();
        // The history is described above.
        let other_tables: Vec<&str> = self
            .salvage
            .incomplete_tables
            .iter()
            .copied()
            .filter(|table| !["conversations", "messages"].contains(table))
            .collect();
        if !other_tables.is_empty() {
            incomplete.push_str(&format!(
                " Some data could not be read from: {}.",
                other_tables.join(", ").replace('_', " ")
            ));
        }
        format!(
            "The database at {} was damaged ({}). Shale recovered {} and {} into a new database.{incomplete} The damaged file was quarantined to {}. This report is also in {}.",
            self.original_path.display(),
            self.reason,
            shale_ui::theme::count_label(
                self.salvage.conversations,
                "conversation",
                "conversations"
            ),
            shale_ui::theme::count_label(self.salvage.messages, "message", "messages"),
            self.quarantine_path.display(),
            self.report_path.display()
        )
    }

    fn report_file_content(&self) -> String {
        let incomplete = if self.salvage.incomplete_tables.is_empty() {
            "none".to_owned()
        } else {
            self.salvage.incomplete_tables.join(", ")
        };
        format!(
            "Shale database recovery, {}\n\n\
             Database: {}\n\
             Damage: {}\n\
             Damaged original: {}\n\
             Recovered conversations: {}\n\
             Recovered messages: {}\n\
             Missing history: {}\n\
             Tables from which rows may be missing: {incomplete}\n",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC"),
            self.original_path.display(),
            self.reason,
            self.quarantine_path.display(),
            self.salvage.conversations,
            self.salvage.messages,
            describe_missing_history(&self.salvage).unwrap_or_else(|| "none".to_owned()),
        )
    }
}

/// A message that is shown at every start until the user closes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupNotice {
    /// Recorded when the user closes the notice.
    pub acknowledge_id: String,
    pub message: String,
}

/// Setting with a JSON array of all recoveries of this database.
const RECOVERY_NOTICES_SETTING: &str = "startup.recovery_notices";

/// Adds `notice` to the recovered database before that is put into place. A crash
/// after this point, or a window that nobody looked at, cannot hide it any more.
fn record_notice(recovered: &Path, id: &str, notice: &DbRecoveryNotice) -> StoreResult<()> {
    let store = Store::open(recovered, Arc::new(MemorySecretStore::new()))?;
    let mut notices = recorded_notices(&store);
    notices.push(json!({ "id": id, "message": notice.notification_message() }));
    store.set_setting_json(RECOVERY_NOTICES_SETTING, &notices)?;
    // Only the main file is moved.
    if checkpoint_store_wal(&store)?.busy != 0 {
        return Err(StoreError::Io(io::ErrorKind::ResourceBusy.into()));
    }
    Ok(())
}

/// An unreadable value counts as empty, because the damage that is being repaired
/// may have hit it and must not stop the recovery.
fn recorded_notices(store: &Store) -> Vec<Value> {
    match store.get_setting_json(RECOVERY_NOTICES_SETTING) {
        Ok(notices) => notices.unwrap_or_default(),
        Err(err) => {
            tracing::warn!(error = %err, "could not read the database recovery notices");
            Vec::new()
        }
    }
}

/// Returns the recoveries of this database that the user has not dismissed yet.
pub(crate) fn pending_recovery_notices(store: &Store) -> Vec<StartupNotice> {
    recorded_notices(store)
        .iter()
        .filter_map(|notice| {
            Some(StartupNotice {
                acknowledge_id: notice["id"].as_str()?.to_owned(),
                message: notice["message"].as_str()?.to_owned(),
            })
        })
        .filter(|notice| !startup_notice_is_acknowledged(store, &notice.acknowledge_id))
        .collect()
}

/// Repairs what a crash during an earlier recovery left behind. Must run before
/// anything opens the database at `db_path`.
///
/// `lock` is the startup lock, or the reason why it could not be taken.
pub(crate) fn finish_interrupted_recovery(
    db_path: &Path,
    lock: &Result<StartupLock, io::Error>,
) -> anyhow::Result<()> {
    if !exchange::exchange_is_pending(db_path) {
        // Without a marker no file has moved, so a work folder holds only copies
        // from a recovery that was killed.
        if lock.is_ok()
            && let Err(err) = exchange::remove_work_dir(db_path)
        {
            tracing::warn!(error = %err, "could not remove an unfinished database recovery");
        }
        return Ok(());
    }
    if let Err(err) = lock {
        anyhow::bail!(
            "the recovery of the database at `{}` was interrupted, and Shale cannot lock its folder to finish it: {err}. Nothing was changed. Check the folder permissions, or launch with `--db <other-path>`",
            db_path.display()
        );
    }
    let outcome = exchange::resolve_interrupted_exchange(db_path)
        .map_err(|unresolved| anyhow::anyhow!("{unresolved}"))?;
    match outcome {
        Some(ExchangeOutcome::Completed) => {
            tracing::warn!(path = %db_path.display(), "finished an interrupted database recovery");
        }
        Some(ExchangeOutcome::Undone) => {
            tracing::warn!(path = %db_path.display(), "undid an interrupted database recovery");
        }
        None => {}
    }
    Ok(())
}

/// Fails with [`DamagedDatabaseError`] if opening `db_path` would create an empty
/// library while the damaged original of an earlier one is next to it.
pub(crate) fn refuse_to_hide_kept_original(db_path: &Path) -> anyhow::Result<()> {
    let reason = match std::fs::symlink_metadata(db_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => "the file is missing",
        Ok(meta) if meta.is_file() && meta.len() == 0 => "the file is empty",
        // Any other problem is reported when the database is opened.
        _ => return Ok(()),
    };
    let kept_original = exchange::newest_kept_database(db_path).map_err(|err| {
        anyhow::anyhow!(
            "there is no database at `{}`, and Shale cannot check its folder for an older one: {err}. Nothing was created. Check the folder permissions, or launch with `--db <other-path>`",
            db_path.display()
        )
    })?;
    match kept_original {
        Some(kept_original) => Err(DamagedDatabaseError {
            path: db_path.to_path_buf(),
            reason: reason.to_owned(),
            kept_original: Some(kept_original),
            salvage: None,
        }
        .into()),
        None => Ok(()),
    }
}

/// Identity of a file at one moment. Any write or replacement changes it.
#[derive(Debug, PartialEq, Eq)]
struct FileState {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

/// States of the main file and the sidecars that hold data.
fn database_state(db_path: &Path) -> io::Result<Vec<Option<FileState>>> {
    ["", "-wal", "-journal"]
        .iter()
        .map(
            |suffix| match std::fs::symlink_metadata(append_path_suffix(db_path, suffix)) {
                Ok(meta) => Ok(Some(FileState {
                    len: meta.len(),
                    modified: meta.modified().ok(),
                    #[cfg(unix)]
                    inode: std::os::unix::fs::MetadataExt::ino(&meta),
                })),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            },
        )
        .collect()
}

/// Replaces the damaged database at `db_path` with a new one that holds every
/// readable row, keeping the damaged files under a `.corrupt.<UTC>` name.
///
/// `lock` is the startup lock, or the reason why it could not be taken. Without it
/// nothing is changed. The caller opens the new database.
pub(crate) fn recover_damaged_database(
    db_path: &Path,
    reason: &str,
    history_loss: HistoryLoss,
    lock: &Result<StartupLock, io::Error>,
) -> anyhow::Result<DbRecoveryNotice> {
    tracing::warn!(
        path = %db_path.display(),
        reason,
        "damaged database detected at startup; recovering readable data"
    );
    let not_recovered = |err: &dyn fmt::Display| {
        anyhow::anyhow!(
            "database at `{}` is damaged ({reason}) and could not be recovered automatically: {err}. The damaged files were kept. Recovery needs write access to the folder and free disk space of about three times the size of the database. You can also launch with `--db <other-path>`",
            db_path.display()
        )
    };
    if let Err(err) = lock {
        return Err(not_recovered(&format_args!(
            "cannot lock the database for this: {err}"
        )));
    }

    let state_before = database_state(db_path).map_err(|err| not_recovered(&err))?;
    // Next to the database, so that the result can be renamed into place.
    let work_dir = WorkDir::create(db_path).map_err(|err| not_recovered(&err))?;
    let salvaged = salvage_database(db_path, &work_dir.path).map_err(|err| not_recovered(&err))?;
    debug_assert_eq!(salvaged.path, work_dir.recovered_file());
    if !salvaged.report.history_complete() && history_loss == HistoryLoss::AskFirst {
        return Err(DamagedDatabaseError {
            path: db_path.to_path_buf(),
            reason: reason.to_owned(),
            kept_original: None,
            salvage: Some(salvaged.report),
        }
        .into());
    }

    let exchange = Exchange::plan(db_path).map_err(|err| not_recovered(&err))?;
    let notice = DbRecoveryNotice {
        original_path: db_path.to_path_buf(),
        quarantine_path: exchange.kept_path(),
        report_path: exchange.report_path(),
        reason: reason.to_owned(),
        salvage: salvaged.report,
    };
    let notice_id = format!("database-recovery:{}", exchange.stamp());
    step()
        .map_err(StoreError::from)
        .and_then(|()| record_notice(&salvaged.path, &notice_id, &notice))
        .map_err(|err| not_recovered(&err))?;

    // The copy lacks whatever another program wrote after it was made.
    let state_now = database_state(db_path).map_err(|err| not_recovered(&err))?;
    if state_now != state_before {
        return Err(not_recovered(
            &"the database changed in the meantime, so another program is still using it. Close all Shale windows and start again",
        ));
    }
    match exchange.run(work_dir, &notice.report_file_content()) {
        Ok(()) => {}
        Err(ExchangeError::Undone(err)) => return Err(not_recovered(&err)),
        Err(ExchangeError::Unresolved { cause, unresolved }) => {
            anyhow::bail!("{unresolved}. The first error was: {cause}");
        }
    }
    tracing::warn!(
        quarantine = %notice.quarantine_path.display(),
        conversations = notice.salvage.conversations,
        messages = notice.salvage.messages,
        incomplete_tables = ?notice.salvage.incomplete_tables,
        "damaged database replaced with a recovered copy"
    );
    Ok(notice)
}

/// Runs before each change to a file, so that tests can stop or fail there.
#[cfg(not(test))]
const fn step() -> io::Result<()> {
    Ok(())
}
#[cfg(test)]
use tests::step;

#[cfg(test)]
mod tests;
