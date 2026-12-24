//! Every fatal startup error must reach the presenter and the log (issue 439).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shale_app::diagnostics::{Diagnostics, RotatingLog};
use shale_app::startup::{
    StartupErrorPresenter, StartupErrorReport, StartupFailed, StartupResources,
    claim_startup_database, prepare_startup,
};
use shale_app::{CliConfig, LaunchRequest};
use shale_core::SecretStore;
use shale_store::{MemorySecretStore, Store};
use tempfile::TempDir;

#[derive(Default)]
struct RecordingPresenter(Mutex<Vec<StartupErrorReport>>);

impl StartupErrorPresenter for RecordingPresenter {
    fn present(&self, report: &StartupErrorReport) {
        self.0.lock().expect("lock reports").push(report.clone());
    }
}

fn secrets() -> Arc<dyn SecretStore> {
    Arc::new(MemorySecretStore::new())
}

/// The two startup steps in the order of the application.
fn start(
    config: &CliConfig,
    diagnostics: &Diagnostics,
    presenter: &RecordingPresenter,
) -> Result<StartupResources, StartupFailed> {
    let launch = LaunchRequest::from_environment(config.quick_ask);
    let claimed = claim_startup_database(config, &launch, Duration::ZERO, diagnostics, presenter)?;
    prepare_startup(config, claimed, secrets(), diagnostics, presenter)
}

/// Runs startup for `db_path`, expecting exactly one presented and logged error.
fn failed_startup(db_path: &Path) -> StartupErrorReport {
    let log_dir = tempfile::tempdir().expect("log dir");
    let log = Arc::new(RotatingLog::open(log_dir.path()).expect("open log"));
    let presenter = RecordingPresenter::default();
    let config = CliConfig {
        db_path: Some(db_path.to_path_buf()),
        ..CliConfig::default()
    };
    let result = start(
        &config,
        &Diagnostics::with_log(Arc::clone(&log)),
        &presenter,
    );
    assert!(
        result.is_err(),
        "startup must fail for {}",
        db_path.display()
    );

    let mut reports = presenter.0.into_inner().expect("take reports");
    assert_eq!(reports.len(), 1, "one error is presented once");
    let report = reports.remove(0);
    assert_eq!(report.log_path.as_deref(), Some(log.path().as_path()));
    let logged = std::fs::read_to_string(log.path()).expect("read log");
    assert!(logged.contains(&report.message), "{logged}");
    report
}

fn dir_with_database() -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    drop(Store::open(&db_path, secrets()).expect("create database"));
    (dir, db_path)
}

#[test]
fn invalid_path_is_presented() {
    let dir = tempfile::tempdir().expect("tempdir");
    let report = failed_startup(dir.path());
    assert!(
        report.message.contains("existing directory"),
        "{}",
        report.message
    );
}

#[test]
fn newer_schema_is_presented_with_the_data_folder() {
    let (dir, db_path) = dir_with_database();
    rusqlite::Connection::open(&db_path)
        .and_then(|conn| {
            conn.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (9999, 'future', 0)",
                [],
            )
        })
        .expect("simulate a newer Shale");
    let report = failed_startup(&db_path);
    assert!(
        report.message.contains("schema v9999"),
        "{}",
        report.message
    );
    assert!(
        report.message.contains("Upgrade Shale"),
        "{}",
        report.message
    );
    assert_eq!(report.data_folder.as_deref(), Some(dir.path()));
}

#[test]
fn locked_database_is_presented() {
    let (_dir, db_path) = dir_with_database();
    let holder = rusqlite::Connection::open(&db_path).expect("second connection");
    // Clearing the seed flags makes the next startup write, which the open write
    // transaction blocks until SQLite's busy timeout expires.
    holder
        .execute_batch("DELETE FROM app_settings; BEGIN IMMEDIATE;")
        .expect("hold the database lock");
    let report = failed_startup(&db_path);
    assert!(
        report.message.contains("locked by another process"),
        "{}",
        report.message
    );
}

#[test]
fn unopenable_database_is_presented_with_the_closest_existing_folder() {
    let dir = tempfile::tempdir().expect("tempdir");
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"not a directory").expect("write blocker");
    // The direct parent does not exist, so path validation passes and opening fails.
    let report = failed_startup(&blocker.join("missing").join("shale.db"));
    assert!(
        report.message.contains("cannot open database"),
        "{}",
        report.message
    );
    assert_eq!(report.data_folder.as_deref(), Some(dir.path()));
}

#[cfg(unix)]
#[test]
fn a_blocked_data_folder_is_not_reported_as_an_unfinished_restore() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir.path().join("blocked");
    std::fs::create_dir(&folder).expect("create folder");
    let set_mode = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    set_mode(0o000);
    if std::fs::read_dir(&folder).is_ok() {
        // Running as root: directory permissions block nothing.
        set_mode(0o700);
        return;
    }
    let report = failed_startup(&folder.join("shale.db"));
    set_mode(0o700);
    assert!(!report.message.contains("restore"), "{}", report.message);
}

#[cfg(unix)]
#[test]
fn corrupt_database_that_cannot_be_quarantined_is_presented() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().expect("tempdir");
    let folder = dir.path().join("read-only");
    std::fs::create_dir(&folder).expect("create folder");
    let db_path = folder.join("shale.db");
    std::fs::write(&db_path, b"this is not a database").expect("write corrupt file");
    let set_mode = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).expect("chmod");
    };
    set_mode(0o500);
    if std::fs::write(folder.join("probe"), b"").is_ok() {
        // Running as root: directory permissions cannot block the quarantine.
        set_mode(0o700);
        return;
    }
    let report = failed_startup(&db_path);
    set_mode(0o700);
    assert!(
        report
            .message
            .contains("could not be recovered automatically"),
        "{}",
        report.message
    );
}

#[cfg(unix)]
#[test]
fn failed_reinitialization_after_quarantine_is_presented() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("shale.db");
    std::fs::write(&db_path, b"this is not a database").expect("write corrupt file");
    // Quarantine leaves symlinked sidecars alone and `Store::open` rejects them.
    std::os::unix::fs::symlink(
        dir.path().join("elsewhere"),
        dir.path().join("shale.db-wal"),
    )
    .expect("create sidecar symlink");
    let report = failed_startup(&db_path);
    assert!(
        report
            .message
            .contains("could not be recovered automatically"),
        "{}",
        report.message
    );
}

#[test]
fn successful_startup_presents_nothing() {
    let (_dir, db_path) = dir_with_database();
    let presenter = RecordingPresenter::default();
    let config = CliConfig {
        db_path: Some(db_path),
        demo_seed: true,
        ..CliConfig::default()
    };
    let resources = start(&config, &Diagnostics::default(), &presenter);
    assert!(resources.is_ok());
    assert!(presenter.0.into_inner().expect("take reports").is_empty());
}
