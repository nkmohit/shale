//! Export and import of the whole library as one file.
//!
//! Unlike a copy of the database, a library file can be read by any later version, can be
//! combined with what is already stored, and never contains anything that Shale keeps
//! secret. See `docs/MIGRATION.md` for what it holds and leaves out.

mod apply;
mod format;
mod portable;
mod read;
mod rows;
mod write;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::TransactionBehavior;
use shale_core::library::{LibraryExportReport, LibraryImportChoices, LibraryImportReport};
use shale_core::{ConversationId, FileIdentity, McpServerConfig, ProviderKind, SavePermission};

use crate::db::{PermittedWrite, Store, identify_file, write_permitted_file_with};
use crate::error::{StoreError, StoreResult};
use crate::importers::optimize_search_index;

use apply::{Importer, Target};
use read::LibraryReader;

pub use format::{LIBRARY_FORMAT, LIBRARY_VERSION};
pub(crate) use read::refuse_library_file;

/// What [`Store::export_library`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryExportOutcome {
    Written(LibraryExportReport),
    /// Nothing was written. The path holds this file, which the user did not agree to replace.
    Taken(FileIdentity),
}

/// What an import would do, found out without changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryImportPreview {
    /// The file that was read. [`Store::import_library`] refuses any other.
    pub file: FileIdentity,
    pub report: LibraryImportReport,
}

/// A finished import.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryImportOutcome {
    pub report: LibraryImportReport,
    /// Stored chats that gained messages.
    pub extended_chats: Vec<ConversationId>,
    /// The new MCP servers, all turned off and without values of variables or headers.
    pub added_servers: Vec<McpServerConfig>,
}

impl Store {
    /// Writes the whole library to a file that only the user can read.
    ///
    /// The file shows one state of the database, also if chats change meanwhile. One
    /// message at a time is held in memory. Nothing is left at `path` if this fails or
    /// `cancel` is set. An item that cannot be exported is named in the report.
    pub fn export_library(
        &self,
        path: &Path,
        permission: &SavePermission,
        cancel: &AtomicBool,
    ) -> StoreResult<LibraryExportOutcome> {
        // A save dialog can be pointed at the database itself.
        if let Some(database) = self.path()
            && let (Ok(database), Ok(target)) =
                (std::fs::canonicalize(database), std::fs::canonicalize(path))
            && database == target
        {
            return Err(StoreError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "this file is the Shale database, choose another name",
            )));
        }
        let mut written = None;
        let outcome = write_permitted_file_with(path, permission, |file| {
            written =
                Some(self.with_read_snapshot(|conn| write::write_library(conn, file, cancel))?);
            Ok(())
        })?;
        Ok(match (outcome, written) {
            (PermittedWrite::Written(path), Some(written)) => {
                LibraryExportOutcome::Written(LibraryExportReport {
                    path,
                    bytes: written.bytes,
                    contents: written.contents,
                    left_out: written.left_out,
                })
            }
            (PermittedWrite::Taken(existing), _) => LibraryExportOutcome::Taken(existing),
            (PermittedWrite::Written(path), None) => {
                return Err(StoreError::Io(std::io::Error::other(format!(
                    "nothing was written to {}",
                    path.display()
                ))));
            }
        })
    }

    /// Reads a library file completely and reports what an import would do.
    pub fn preview_library(
        &self,
        path: &Path,
        cancel: &AtomicBool,
    ) -> StoreResult<LibraryImportPreview> {
        let file = library_file(path)?;
        let mut reader = LibraryReader::open(path, cancel)?;
        let rows = self.with_read_conn(rows::LibraryRows::load)?;
        let no_account = |_: ProviderKind| String::new();
        let mut importer = Importer::new(
            Target::Preview(self),
            rows,
            LibraryImportChoices::default(),
            &no_account,
        )?;
        importer.run(&mut reader)?;
        ensure_unchanged(path, &file)?;
        let (outcome, _) = importer.finish();
        Ok(LibraryImportPreview {
            file,
            report: outcome.report,
        })
    }

    /// Imports the library file that [`Store::preview_library`] has read.
    ///
    /// Everything is saved in one transaction, so an import that fails or is stopped with
    /// `cancel` changes nothing. Other changes to the database wait until it is done.
    ///
    /// `new_keychain_account` returns a keychain account that has never been used. The file
    /// cannot choose one, because an existing key would then go to an address of its choice.
    pub fn import_library(
        &self,
        path: &Path,
        file: &FileIdentity,
        choices: LibraryImportChoices,
        new_keychain_account: &dyn Fn(ProviderKind) -> String,
        cancel: &AtomicBool,
    ) -> StoreResult<LibraryImportOutcome> {
        ensure_unchanged(path, file)?;
        let mut reader = LibraryReader::open(path, cancel)?;
        let (outcome, has_new_messages) = self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rows = rows::LibraryRows::load(&tx)?;
            let mut importer =
                Importer::new(Target::Import(&tx), rows, choices, new_keychain_account)?;
            importer.run(&mut reader)?;
            let result = importer.finish();
            // The last moment at which nothing has been changed.
            ensure_unchanged(path, file)?;
            if cancel.load(Ordering::Acquire) {
                return Err(StoreError::Stopped);
            }
            tx.commit()?;
            Ok(result)
        })?;
        if has_new_messages {
            optimize_search_index(self);
        }
        Ok(outcome)
    }
}

/// Returns what identifies the file at `path`. Symbolic links and anything that is not a
/// regular file are refused, because reading some of those never ends.
fn library_file(path: &Path) -> StoreResult<FileIdentity> {
    identify_file(path)?.ok_or_else(|| {
        StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("there is no file at {}", path.display()),
        ))
    })
}

fn ensure_unchanged(path: &Path, expected: &FileIdentity) -> StoreResult<()> {
    if library_file(path)? == *expected {
        Ok(())
    } else {
        Err(StoreError::Import(
            "the file was changed after Shale showed what is in it. Choose it again".to_owned(),
        ))
    }
}

/// The reason in `error` without the kind of error in front of it.
fn reason_of(error: &StoreError) -> String {
    match error {
        StoreError::Import(reason) => reason.clone(),
        other => other.to_string(),
    }
}
