//! Startup steps that can fail before any window exists, and how to report them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shale_core::SecretStore;
use shale_store::{DefaultDatabase, PreparedDatabase};
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::cli::{
    CliConfig, DamagedDatabaseError, OpenedStore, database_location_error_message,
    open_store_accepting_history_loss, open_store_with_recovery, prepare_startup_database,
    validate_db_path,
};
use crate::demo::seed_demo_data;
use crate::diagnostics::Diagnostics;
use crate::single_instance::{LaunchClaim, LaunchRequest, RunningInstance, claim_or_forward};
use crate::windows_console::attach_parent_console;
use crate::windows_dialog::ask_to_retry;

/// Everything a presenter needs to explain a fatal startup error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupErrorReport {
    /// Actionable description of what failed and what to try.
    pub message: String,
    /// Folder holding the database, or its closest existing ancestor.
    pub data_folder: Option<PathBuf>,
    /// Log file that also received the error.
    pub log_path: Option<PathBuf>,
}

/// Shows a fatal startup error to a user who may have no terminal.
pub trait StartupErrorPresenter {
    fn present(&self, report: &StartupErrorReport);
}

/// Resources created before the first window opens.
pub struct StartupResources {
    /// The database that `opened` uses and how its location was chosen.
    pub database: DefaultDatabase,
    pub opened: OpenedStore,
    pub runtime: Runtime,
    /// Keep it until the engine has stopped and the database is settled.
    pub instance: Arc<RunningInstance>,
}

/// The database that this process will open, and the proof that no other Shale
/// uses it. Nothing may open, recover or replace the database without it.
#[derive(Debug)]
pub struct ClaimedDatabase {
    pub prepared: PreparedDatabase,
    pub instance: Arc<RunningInstance>,
}

/// Why [`claim_startup_database`] or [`prepare_startup`] returned nothing to run.
#[derive(Debug)]
pub enum StartupFailed {
    /// A running Shale has shown a window for this launch. This is a success.
    Forwarded,
    /// A fatal error that was already logged and presented.
    Presented,
    /// The user has to be asked first. Nothing was presented.
    HistoryUnreadable(Box<UnreadableHistory>),
}

/// A database whose history cannot be read completely.
#[derive(Debug)]
pub struct UnreadableHistory {
    pub damaged: DamagedDatabaseError,
    /// Keep both while the user is asked, so that no other start moves the files.
    pub prepared: PreparedDatabase,
    pub instance: Arc<RunningInstance>,
}

/// Chooses the database and makes this process its only user, or hands `launch` to the
/// Shale that already uses it.
///
/// This comes before the keychain and before anything opens, recovers or migrates the
/// database. Any failure is written to stderr and the log file and then handed to
/// `presenter`, so no error branch can end the process silently.
///
/// # Errors
///
/// See [`StartupFailed`].
pub fn claim_startup_database(
    config: &CliConfig,
    launch: &LaunchRequest,
    claim_timeout: Duration,
    diagnostics: &Diagnostics,
    presenter: &dyn StartupErrorPresenter,
) -> Result<ClaimedDatabase, StartupFailed> {
    let prepared = choose_database(config).map_err(|message| {
        if cfg!(windows) {
            // The retry dialog has already shown it.
            log_startup_error(&message, diagnostics);
        } else {
            report_startup_error(&message, &config.resolved_db_path(), diagnostics, presenter);
        }
        StartupFailed::Presented
    })?;
    // The path that is really opened, which on Windows can be the old location.
    let db_path = prepared.database.path.clone();
    let claim = validate_db_path(&db_path)
        .map_err(anyhow::Error::msg)
        .and_then(|()| claim_or_forward(&db_path, launch, claim_timeout));
    match claim {
        Ok(LaunchClaim::Primary(instance)) => Ok(ClaimedDatabase {
            prepared,
            instance: Arc::new(instance),
        }),
        Ok(LaunchClaim::Forwarded) => Err(StartupFailed::Forwarded),
        Err(err) => {
            drop(prepared);
            report_startup_error(&format!("{err:#}"), &db_path, diagnostics, presenter);
            Err(StartupFailed::Presented)
        }
    }
}

/// Opens the claimed database, seeds demo data, and builds the Tokio runtime.
///
/// Failures are reported as in [`claim_startup_database`]. The claim is given up before
/// that, so that a new start can try again while this one still shows the error.
///
/// # Errors
///
/// See [`StartupFailed`].
pub fn prepare_startup(
    config: &CliConfig,
    claimed: ClaimedDatabase,
    secrets: Arc<dyn SecretStore>,
    diagnostics: &Diagnostics,
    presenter: &dyn StartupErrorPresenter,
) -> Result<StartupResources, StartupFailed> {
    let ClaimedDatabase { prepared, instance } = claimed;
    let database = prepared.database.clone();
    let result = match open_store_with_recovery(&database.path, secrets) {
        Ok(opened) => {
            // Another Shale may move the file only while no process has it open.
            drop(prepared);
            create_resources(config, database.clone(), opened, Arc::clone(&instance))
        }
        Err(err) => match err.downcast::<DamagedDatabaseError>() {
            Ok(damaged) => {
                instance.set_asking_user();
                return Err(StartupFailed::HistoryUnreadable(Box::new(
                    UnreadableHistory {
                        damaged,
                        prepared,
                        instance,
                    },
                )));
            }
            Err(err) => {
                drop(prepared);
                Err(err)
            }
        },
    };
    result.map_err(|err| {
        drop(instance);
        report_startup_error(&format!("{err:#}"), &database.path, diagnostics, presenter);
        StartupFailed::Presented
    })
}

/// Like [`prepare_startup`], but starts without the unreadable part of the history. Only call
/// this after the user agreed. The caller shows the error.
///
/// # Errors
///
/// Fails when the new database or the runtime cannot be created.
pub fn prepare_startup_without_history(
    config: &CliConfig,
    prepared: &PreparedDatabase,
    instance: Arc<RunningInstance>,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<StartupResources> {
    let database = prepared.database.clone();
    let opened = open_store_accepting_history_loss(&database.path, secrets)?;
    create_resources(config, database, opened, instance)
}

/// Runs before the store and the window open: normally a quick rename, and only
/// on the first launch after upgrading on Windows.
fn choose_database(config: &CliConfig) -> Result<PreparedDatabase, String> {
    loop {
        match prepare_startup_database(config) {
            Ok(prepared) => return Ok(prepared),
            Err(err) => {
                let message = database_location_error_message(&err);
                tracing::error!(error = %err, "cannot choose a database");
                if !ask_to_retry(&message) {
                    return Err(message);
                }
            }
        }
    }
}

/// Writes a fatal startup error to stderr and the log file, then presents it.
///
/// On macOS a presenter that opens a window does not return.
pub fn report_startup_error(
    message: &str,
    db_path: &Path,
    diagnostics: &Diagnostics,
    presenter: &dyn StartupErrorPresenter,
) {
    log_startup_error(message, diagnostics);
    presenter.present(&StartupErrorReport {
        message: message.to_owned(),
        data_folder: existing_data_folder(db_path),
        log_path: diagnostics.log_path(),
    });
}

fn log_startup_error(message: &str, diagnostics: &Diagnostics) {
    attach_parent_console();
    eprintln!("shale failed to start: {message}");
    diagnostics.record_startup_error(message);
}

fn create_resources(
    config: &CliConfig,
    database: DefaultDatabase,
    opened: OpenedStore,
    instance: Arc<RunningInstance>,
) -> anyhow::Result<StartupResources> {
    if config.demo_seed {
        let seeded = seed_demo_data(&opened.store)
            .map_err(|err| anyhow::anyhow!("could not add the demo conversations: {err:#}"))?;
        if seeded > 0 {
            tracing::info!(seeded, "seeded demo conversations into local database");
        }
    }
    let runtime = RuntimeBuilder::new_multi_thread()
        .worker_threads(4)
        .thread_name("shale-engine")
        .enable_all()
        .build()
        .map_err(|err| {
            anyhow::anyhow!(
                "could not start background workers: {err}. Close other applications and try again"
            )
        })?;
    Ok(StartupResources {
        database,
        opened,
        runtime,
        instance,
    })
}

/// Finds a folder the system file manager can open for `db_path`.
fn existing_data_folder(db_path: &Path) -> Option<PathBuf> {
    if db_path.as_os_str() == ":memory:" {
        return None;
    }
    let absolute = std::path::absolute(db_path).ok()?;
    absolute
        .ancestors()
        .skip(1)
        .find(|folder| folder.is_dir())
        .map(Path::to_path_buf)
}
