//! Typed errors for the storage layer.

use std::path::PathBuf;

use thiserror::Error;

use crate::importers::ImportReport;

/// Storage layer errors.
///
/// Error messages never contain secret values: secret-store failures carry only
/// the backend's own description of the failure.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("core domain error: {0}")]
    Core(#[from] shale_core::CoreError),

    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("secret store error: {0}")]
    SecretStore(String),

    /// A requested row does not exist.
    #[error("{entity} not found: {id}")]
    NotFound { entity: &'static str, id: String },

    /// Persisted data could not be decoded into a domain type.
    #[error("corrupt data in {context}: {reason}")]
    Corrupt {
        context: &'static str,
        reason: String,
    },

    /// The database was written by a newer version of Shale.
    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: i64, supported: i64 },

    /// Another (newer) process migrated the database schema while this handle was open.
    #[error(
        "database schema changed from supported version {supported} to {found}; \
         Shale was updated, restart to continue"
    )]
    SchemaChangedUnderneath { found: i64, supported: i64 },

    /// Another connection has the database open.
    #[error("the database {} is in use; quit Shale and every other program that has it open, then try again", .0.display())]
    InUse(std::path::PathBuf),

    /// It is unknown whether a database exists at `location`, so no new one was
    /// created that would hide it.
    #[error("cannot tell whether a database exists at {location}: {reason}")]
    DatabaseUnreachable { location: String, reason: String },

    /// Another process is moving or opening the default database.
    #[error("another Shale is still preparing the database at {}", target.display())]
    DatabaseMoveInProgress { target: PathBuf },

    /// An import source could not be read or parsed.
    #[error("import error: {0}")]
    Import(String),

    /// A mutation was rejected because its inputs violate a storage invariant (such as a folder
    /// cycle or maximum nesting depth).
    #[error("{0}")]
    InvalidInput(String),

    /// An import stopped after some of its conversations were already saved.
    #[error("{source}{}", kept_conversations_note(.report))]
    ImportInterrupted {
        source: Box<StoreError>,
        /// What was saved or skipped before the error.
        report: Box<ImportReport>,
    },

    /// The user stopped a library export or import before anything was written or changed.
    #[error("stopped")]
    Stopped,

    /// A JSON export would be larger than the importer accepts.
    #[error(
        "the JSON export would be {bytes} bytes, but Shale can import at most {limit} bytes; \
         export as Markdown instead, which leaves out the attachments"
    )]
    ExportTooLarge { bytes: usize, limit: usize },

    /// A JSON export would be refused by the importer for its content.
    #[error(
        "Shale could not import this JSON export again: {reason}; \
         export as Markdown instead, which leaves out the attachments"
    )]
    ExportNotImportable { reason: String },
    /// Multi-device sync could not run or could not read a remote file.
    #[error("sync: {0}")]
    Sync(#[from] crate::sync::SyncError),

    /// A thread panicked while using the connection and its transaction could not
    /// be rolled back.
    #[error("database connection lock poisoned")]
    LockPoisoned,
}

fn kept_conversations_note(report: &ImportReport) -> String {
    match report.conversations_imported {
        0 => String::new(),
        1 => " (1 conversation imported before the error was kept)".to_owned(),
        kept => format!(" ({kept} conversations imported before the error were kept)"),
    }
}

/// Result alias for `shale-store`.
pub type StoreResult<T> = Result<T, StoreError>;

impl StoreError {
    pub(crate) fn corrupt(context: &'static str, reason: impl ToString) -> Self {
        Self::Corrupt {
            context,
            reason: reason.to_string(),
        }
    }

    pub(crate) fn not_found(entity: &'static str, id: impl ToString) -> Self {
        Self::NotFound {
            entity,
            id: id.to_string(),
        }
    }
}
