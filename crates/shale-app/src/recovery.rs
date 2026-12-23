//! Recovery of a damaged database during startup.
//!
//! The damaged files are never edited or deleted. Readable rows are copied into a
//! new database first, and only when that is complete are the damaged files
//! renamed and the new database put in their place.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use shale_core::SecretStore;
use shale_store::{SalvageReport, Store, salvage_database};

use crate::cli::{OpenedStore, append_path_suffix};

/// What to do when none of the old chat history can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryLoss {
    /// Fail with [`DamagedDatabaseError`] and leave all files in place.
    AskFirst,
    /// Continue with whatever else was recovered.
    Accepted,
}

/// The database is damaged and none of its chat history could be recovered.
///
/// Nothing was moved or changed. Continuing means starting without the history,
/// which is the user's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DamagedDatabaseError {
    pub path: PathBuf,
    /// Diagnostic reason returned by SQLite / storage verification.
    pub reason: String,
}

impl fmt::Display for DamagedDatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "database at `{}` is damaged ({}) and its chat history could not be recovered. Nothing was moved or changed. Restore a backup of this file, or launch with `--db <other-path>`",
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
    /// Diagnostic reason returned by SQLite / storage verification.
    pub reason: String,
    /// What the new database contains.
    pub salvage: SalvageReport,
}

impl DbRecoveryNotice {
    /// Formats a user-facing notification message describing the recovery.
    #[must_use]
    pub fn notification_message(&self) -> String {
        let incomplete = if self.salvage.incomplete_tables.is_empty() {
            String::new()
        } else {
            format!(
                " Some data could not be read from: {}.",
                self.salvage.incomplete_tables.join(", ").replace('_', " ")
            )
        };
        format!(
            "The database at {} was damaged ({}). Shale recovered {} conversations and {} messages into a new database.{incomplete} The damaged file was quarantined to {}.",
            self.original_path.display(),
            self.reason,
            self.salvage.conversations,
            self.salvage.messages,
            self.quarantine_path.display()
        )
    }
}

/// Replaces the damaged database at `db_path` with a new one that holds every
/// readable row, keeping the damaged files under a `.corrupt.<UTC>` name.
pub(crate) fn recover_damaged_database(
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
    reason: &str,
    history_loss: HistoryLoss,
) -> anyhow::Result<OpenedStore> {
    tracing::warn!(
        path = %db_path.display(),
        reason,
        "damaged database detected at startup; recovering readable data"
    );
    let not_recovered = |err: &dyn fmt::Display| {
        anyhow::anyhow!(
            "database at `{}` is damaged ({reason}) and could not be recovered automatically: {err}. The damaged files were kept. Check free disk space and folder permissions, or launch with `--db <other-path>`",
            db_path.display()
        )
    };

    // Next to the database, so that the result can be renamed into place.
    let work_dir = WorkDir::create(db_path).map_err(|err| not_recovered(&err))?;
    let salvaged = salvage_database(db_path, &work_dir.path).map_err(|err| not_recovered(&err))?;
    if salvaged.report.history_lost() && history_loss == HistoryLoss::AskFirst {
        return Err(DamagedDatabaseError {
            path: db_path.to_path_buf(),
            reason: reason.to_owned(),
        }
        .into());
    }

    let quarantine_path = quarantine_corrupt_db(db_path).map_err(|err| {
        anyhow::anyhow!(
            "database at `{}` is corrupt ({reason}) and could not be quarantined: {err}. Move or back up the file manually, or launch with `--db <other-path>`",
            db_path.display()
        )
    })?;
    if let Err(err) = std::fs::rename(&salvaged.path, db_path) {
        // Put the damaged files back so that the next start tries again instead
        // of finding no database and creating an empty one.
        let restored = restore_quarantined_db(&quarantine_path, db_path);
        return Err(match restored {
            Ok(()) => not_recovered(&err),
            Err(restore_err) => anyhow::anyhow!(
                "{}. They are now at `{}` because moving them back failed: {restore_err}",
                not_recovered(&err),
                quarantine_path.display()
            ),
        });
    }

    let store = Store::open(db_path, secrets).map_err(|err| {
        anyhow::anyhow!(
            "quarantined corrupt database to `{}` but failed to open the recovered database at `{}`: {err}",
            quarantine_path.display(),
            db_path.display()
        )
    })?;
    let notice = DbRecoveryNotice {
        original_path: db_path.to_path_buf(),
        quarantine_path,
        reason: reason.to_owned(),
        salvage: salvaged.report,
    };
    tracing::warn!(
        quarantine = %notice.quarantine_path.display(),
        conversations = notice.salvage.conversations,
        messages = notice.salvage.messages,
        incomplete_tables = ?notice.salvage.incomplete_tables,
        "damaged database replaced with a recovered copy"
    );
    Ok(OpenedStore {
        store: Arc::new(store),
        recovery_notice: Some(notice),
    })
}

/// Files that belong to a database, sidecars first. If a move is interrupted, the
/// main file is then still in place: SQLite would create a new database for a
/// missing main file and delete the WAL that it finds next to it.
const DATABASE_FILE_SUFFIXES: [&str; 4] = ["-wal", "-journal", "-shm", ""];

/// Moves a corrupt SQLite file together with its `-wal`, `-journal`, and `-shm`
/// sidecars to a timestamped `.corrupt.<UTC>` quarantine path.
///
/// If any file cannot be moved, the others are moved back and an error is
/// returned. No file is ever deleted.
pub fn quarantine_corrupt_db(db_path: &Path) -> io::Result<PathBuf> {
    quarantine_with(db_path, |from, to| std::fs::rename(from, to))
}

fn quarantine_with(
    db_path: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    let mut suffixes = Vec::new();
    for suffix in DATABASE_FILE_SUFFIXES {
        let path = append_path_suffix(db_path, suffix);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => suffixes.push(suffix),
            Err(err) if err.kind() == io::ErrorKind::NotFound && !suffix.is_empty() => {}
            Err(err) => return Err(err),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("`{}` is not a regular file", path.display()),
                ));
            }
        }
    }

    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut quarantine_path = append_path_suffix(db_path, &format!(".corrupt.{stamp}"));
    let mut counter: u32 = 1;
    while DATABASE_FILE_SUFFIXES
        .iter()
        .any(|suffix| append_path_suffix(&quarantine_path, suffix).exists())
    {
        quarantine_path = append_path_suffix(db_path, &format!(".corrupt.{stamp}.{counter}"));
        counter = counter.saturating_add(1);
    }

    for (index, suffix) in suffixes.iter().enumerate() {
        let from = append_path_suffix(db_path, suffix);
        let to = append_path_suffix(&quarantine_path, suffix);
        let Err(err) = rename(&from, &to) else {
            continue;
        };
        for moved in suffixes[..index].iter().rev() {
            let moved_to = append_path_suffix(&quarantine_path, moved);
            if let Err(undo_err) = rename(&moved_to, &append_path_suffix(db_path, moved)) {
                return Err(io::Error::new(
                    err.kind(),
                    format!(
                        "{err}; `{}` could not be moved back: {undo_err}",
                        moved_to.display()
                    ),
                ));
            }
        }
        return Err(io::Error::new(
            err.kind(),
            format!("cannot move `{}`: {err}", from.display()),
        ));
    }
    Ok(quarantine_path)
}

/// Undoes [`quarantine_corrupt_db`], main file first for the reason given at
/// [`DATABASE_FILE_SUFFIXES`].
fn restore_quarantined_db(quarantine_path: &Path, db_path: &Path) -> io::Result<()> {
    for suffix in DATABASE_FILE_SUFFIXES.iter().rev() {
        let from = append_path_suffix(quarantine_path, suffix);
        if from.exists() {
            std::fs::rename(&from, append_path_suffix(db_path, suffix))?;
        }
    }
    Ok(())
}

/// Private directory for copies made during recovery, removed on drop.
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn create(db_path: &Path) -> io::Result<Self> {
        let stamp = Utc::now().timestamp_micros();
        let path = append_path_suffix(
            db_path,
            &format!(".recovery-{stamp}-{}", std::process::id()),
        );
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self { path })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "failed to remove temporary database recovery folder"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_database_files(dir: &Path) -> PathBuf {
        let db_path = dir.join("shale.db");
        for suffix in DATABASE_FILE_SUFFIXES {
            let content = format!("content of {suffix}");
            std::fs::write(append_path_suffix(&db_path, suffix), content).expect("write file");
        }
        db_path
    }

    fn assert_files_at(db_path: &Path) {
        for suffix in DATABASE_FILE_SUFFIXES {
            assert_eq!(
                std::fs::read_to_string(append_path_suffix(db_path, suffix)).expect("read file"),
                format!("content of {suffix}")
            );
        }
    }

    #[test]
    fn a_failed_rename_of_any_file_keeps_all_files_in_place() {
        for failing in DATABASE_FILE_SUFFIXES {
            let dir = tempfile::tempdir().expect("tempdir");
            let db_path = write_database_files(dir.path());
            let blocked = append_path_suffix(&db_path, failing);
            let result = quarantine_with(&db_path, |from, to| {
                if from == blocked {
                    return Err(io::Error::from(io::ErrorKind::PermissionDenied));
                }
                std::fs::rename(from, to)
            });
            let err = result.expect_err("quarantine must be aborted");
            assert!(err.to_string().contains("cannot move"), "{err}");
            assert_files_at(&db_path);
            assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 4);
        }
    }

    #[test]
    fn quarantine_moves_every_file_and_can_be_undone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = write_database_files(dir.path());
        let quarantine_path = quarantine_corrupt_db(&db_path).expect("quarantine");
        assert_files_at(&quarantine_path);
        assert!(!db_path.exists());
        restore_quarantined_db(&quarantine_path, &db_path).expect("restore");
        assert_files_at(&db_path);
    }
}
