//! Lock that lets only one process at a time open, recover, or replace a database.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::cli::append_path_suffix;

const LOCK_FILE_SUFFIX: &str = ".recovery.lock";
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Held from before the first look at the database files until the database is
/// open.
///
/// This is an advisory lock on `<database>.recovery.lock`, which the operating
/// system releases when the process ends for any reason. The file itself is never
/// deleted, because two processes could then lock two different files of that name.
#[derive(Debug)]
pub(crate) struct StartupLock {
    _file: File,
}

#[derive(Debug)]
pub(crate) enum StartupLockError {
    /// Another process still held the lock after the timeout.
    Busy,
    /// The lock file cannot be created or locked, for example in a read-only folder.
    Unavailable(io::Error),
}

impl StartupLock {
    pub(crate) fn acquire(db_path: &Path, timeout: Duration) -> Result<Self, StartupLockError> {
        let file = open_lock_file(db_path).map_err(StartupLockError::Unavailable)?;
        let deadline = Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(RETRY_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => return Err(StartupLockError::Busy),
                Err(TryLockError::Error(err)) => return Err(StartupLockError::Unavailable(err)),
            }
        }
    }
}

fn open_lock_file(db_path: &Path) -> io::Result<File> {
    let path = append_path_suffix(db_path, LOCK_FILE_SUFFIX);
    // Opening a FIFO would block, and a symlink could point anywhere.
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` is not a regular file", path.display()),
            ));
        }
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    #[cfg(windows)]
    {
        shale_store::windows_acl::open_or_create_private_file(&path, true)
    }
    #[cfg(not(windows))]
    {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(path)
    }
}
