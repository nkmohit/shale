//! Startup steps that can fail before any window exists, and how to report them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shale_core::SecretStore;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};

use crate::cli::{CliConfig, OpenedStore, open_store_with_recovery};
use crate::demo::seed_demo_data;
use crate::diagnostics::Diagnostics;
use crate::windows_console::attach_parent_console;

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
    pub opened: OpenedStore,
    pub runtime: Runtime,
}

/// A fatal startup error that was already logged and presented.
#[derive(Debug)]
pub struct StartupFailed;

/// Opens the database, seeds demo data, and builds the Tokio runtime.
///
/// Any failure is written to stderr and the log file and then handed to
/// `presenter`, so no error branch can end the process silently.
pub fn prepare_startup(
    config: &CliConfig,
    secrets: Arc<dyn SecretStore>,
    diagnostics: &Diagnostics,
    presenter: &dyn StartupErrorPresenter,
) -> Result<StartupResources, StartupFailed> {
    let db_path = config.resolved_db_path();
    create_resources(config, &db_path, secrets).map_err(|err| {
        report_startup_error(&format!("{err:#}"), &db_path, diagnostics, presenter);
        StartupFailed
    })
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
    attach_parent_console();
    eprintln!("shale failed to start: {message}");
    diagnostics.record_startup_error(message);
    presenter.present(&StartupErrorReport {
        message: message.to_owned(),
        data_folder: existing_data_folder(db_path),
        log_path: diagnostics.log_path(),
    });
}

fn create_resources(
    config: &CliConfig,
    db_path: &Path,
    secrets: Arc<dyn SecretStore>,
) -> anyhow::Result<StartupResources> {
    let opened = open_store_with_recovery(db_path, secrets)?;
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
    Ok(StartupResources { opened, runtime })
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
