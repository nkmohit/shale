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
mod steps;
mod write;

use std::path::Path;
use std::sync::atomic::AtomicBool;

use shale_core::library::{LibraryExportReport, LibraryImportChoices, LibraryImportReport};
use shale_core::{ConversationId, FileIdentity, McpServerConfig, ProviderKind, SavePermission};

use crate::db::{PermittedWrite, Store, identify_file, write_permitted_file_with};
use crate::error::{StoreError, StoreResult};

use apply::{Importer, Target};
use read::LibraryReader;
use steps::{Steps, merge_search_index};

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
        let no_account = |_: ProviderKind| String::new();
        let mut importer = self.with_read_conn(|conn| {
            Importer::new(conn, LibraryImportChoices::default(), &no_account)
        })?;
        importer.run_setup(&mut reader, None)?;
        importer.run_items(&mut reader, Target::Preview(self))?;
        ensure_unchanged(path, &file)?;
        Ok(LibraryImportPreview {
            file,
            report: importer.finish().report,
        })
    }

    /// Imports the library file that [`Store::preview_library`] has read.
    ///
    /// Writes in short steps, so that other changes to the database wait only for a
    /// moment. An import that fails or is stopped with `cancel` therefore keeps what it has
    /// added so far, and says so in [`LibraryImportReport::unfinished`]. Importing the same
    /// file again adds the rest. An error means that nothing was changed.
    ///
    /// `new_keychain_account` returns a keychain account that has never been used. The file
    /// cannot choose one, because an existing key would then go to an address of its choice.
    ///
    /// The settings are replaced at the very end. The caller has to load them right away.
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
        // Before each step, so that nothing is saved from a file that the user has not seen.
        let check_file = || ensure_unchanged(path, file);
        let mut importer = self.with_tx(|tx| {
            let mut importer = Importer::new(tx, choices, new_keychain_account)?;
            importer.run_setup(&mut reader, Some(tx))?;
            check_file()?;
            Ok(importer)
        })?;
        let steps = Steps::new(self, &check_file);
        let result = importer
            .run_items(&mut reader, Target::Import(&steps))
            .and_then(|()| {
                if importer.has_new_messages() {
                    merge_search_index(self, cancel);
                }
                // Nothing may follow that takes time. The windows still have the old settings,
                // and changing one of them saves all, until the caller has loaded these.
                importer.replace_settings(&steps, cancel)
            });
        if let Err(error) = result {
            if !importer.has_changed_anything() {
                return Err(error);
            }
            importer.set_unfinished(match error {
                StoreError::Stopped => "you stopped it".to_owned(),
                error => reason_of(&error),
            });
        }
        Ok(importer.finish())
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
