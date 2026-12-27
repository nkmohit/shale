//! Puts a recovered database in the place of the damaged one.
//!
//! The exchange takes several renames, and a crash or power cut can come between
//! any two of them. A marker file that names all of them is therefore on disk
//! before the first one, and [`resolve_interrupted_exchange`] finishes or undoes
//! the exchange at the next start, before anything opens the database.
//!
//! No step overwrites a file or deletes one that belongs to a database. If the
//! files are not in a state that an interrupted exchange can leave, nothing is
//! changed and the user is told.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use chrono::Utc;
use serde_json::{Value, json};

use super::step;
use crate::cli::append_path_suffix;

/// Files that belong to a database, sidecars first. The main file moves last, so
/// that no program finds a WAL without its database, which SQLite would delete.
pub(super) const DATABASE_FILE_SUFFIXES: [&str; 4] = ["-wal", "-journal", "-shm", ""];

const KEPT_INFIX: &str = ".corrupt.";
const REPORT_SUFFIX: &str = ".report.txt";
const MARKER_SUFFIX: &str = ".recovery-pending";
const WORK_DIR_SUFFIX: &str = ".recovery-work";
const MARKER_VERSION: u64 = 1;

/// Name of the recovered database inside the [`WorkDir`], as `salvage_database`
/// creates it. While it is there, the exchange is not complete.
const RECOVERED_FILE_NAME: &str = "salvaged.db";

/// The planned names of one exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Exchange {
    db_path: PathBuf,
    /// UTC time, plus a counter if that name was taken.
    stamp: String,
    /// Suffixes of the files that exist and have to move, in order.
    suffixes: Vec<&'static str>,
    /// Tells the damaged main file from a backup that somebody puts in its place.
    main_file: MainFileId,
}

/// Size and modification time of the main file, which a rename does not change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MainFileId {
    len: u64,
    /// Nanoseconds since 1970 as text, because JSON numbers are not that precise.
    modified: String,
}

impl MainFileId {
    fn read(path: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        let modified = match meta.modified()?.duration_since(UNIX_EPOCH) {
            Ok(after) => after.as_nanos().to_string(),
            Err(before) => format!("-{}", before.duration().as_nanos()),
        };
        Ok(Self {
            len: meta.len(),
            modified,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExchangeOutcome {
    /// The recovered database is in place and the damaged one is kept.
    Completed,
    /// The damaged database is back in its place.
    Undone,
}

#[derive(Debug)]
pub(super) enum ExchangeError {
    /// The damaged database is in its place, as before.
    Undone(io::Error),
    /// Some files may have moved. The marker is kept for the next start.
    Unresolved {
        cause: io::Error,
        unresolved: UnresolvedExchange,
    },
}

/// An interrupted exchange that could be neither finished nor undone.
#[derive(Debug)]
pub(super) struct UnresolvedExchange {
    db_path: PathBuf,
    detail: String,
}

impl std::fmt::Display for UnresolvedExchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Replacing the damaged database at `{}` was interrupted, and Shale could not put its files in order: {}. No file was overwritten or deleted. Close other Shale windows and start Shale again. If this message comes back, first copy all files whose names start with `{}` to a safe place. Then delete `{}` to start with the files as they are now, or launch with `--db <other-path>`",
            self.db_path.display(),
            self.detail,
            self.db_path
                .file_name()
                .unwrap_or(self.db_path.as_os_str())
                .display(),
            marker_path(&self.db_path).display(),
        )
    }
}

impl Exchange {
    /// Chooses unused names for the files of the damaged database at `db_path`.
    pub(super) fn plan(db_path: &Path) -> io::Result<Self> {
        let mut suffixes = Vec::new();
        for suffix in DATABASE_FILE_SUFFIXES {
            let path = append_path_suffix(db_path, suffix);
            if is_present(&path)? {
                suffixes.push(suffix);
            } else if suffix.is_empty() {
                return Err(io::ErrorKind::NotFound.into());
            }
        }

        let main_file = MainFileId::read(db_path)?;
        let time = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let mut stamp = time.clone();
        let mut counter: u32 = 1;
        loop {
            let exchange = Self {
                db_path: db_path.to_path_buf(),
                stamp: stamp.clone(),
                suffixes: suffixes.clone(),
                main_file: main_file.clone(),
            };
            let mut taken = is_present(&exchange.report_path())?;
            for suffix in DATABASE_FILE_SUFFIXES {
                taken |= is_present(&exchange.kept_file(suffix))?;
            }
            if !taken {
                return Ok(exchange);
            }
            stamp = format!("{time}.{counter}");
            counter = counter.saturating_add(1);
        }
    }

    /// Where the damaged main file goes.
    pub(super) fn kept_path(&self) -> PathBuf {
        self.kept_file("")
    }

    /// Text file next to the kept database that says what was recovered.
    pub(super) fn report_path(&self) -> PathBuf {
        self.kept_file(REPORT_SUFFIX)
    }

    /// Identifies this recovery among all recoveries of the same database.
    pub(super) fn stamp(&self) -> &str {
        &self.stamp
    }

    fn kept_file(&self, suffix: &str) -> PathBuf {
        append_path_suffix(
            &self.db_path,
            &format!("{KEPT_INFIX}{}{suffix}", self.stamp),
        )
    }

    /// Moves the damaged files aside, the recovered database from `work_dir` into
    /// their place, and writes `report` next to the damaged files.
    ///
    /// The caller must hold the startup lock.
    pub(super) fn run(&self, work_dir: WorkDir, report: &str) -> Result<(), ExchangeError> {
        let prepared = sync_file(&work_dir.recovered_file())
            .and_then(|()| self.write_marker(&work_dir))
            .map_err(ExchangeError::Undone);
        if prepared.is_err() && !is_present(&marker_path(&self.db_path)).unwrap_or(true) {
            return prepared;
        }
        // From here on the files in the work folder belong to the marker.
        work_dir.keep();
        let moved = match prepared {
            Ok(()) => self.move_files(report),
            Err(ExchangeError::Undone(err)) => Err(err),
            Err(other) => return Err(other),
        };
        match (moved, self.resolve()) {
            (_, Ok(ExchangeOutcome::Completed)) => Ok(()),
            (Err(cause), Ok(ExchangeOutcome::Undone)) => Err(ExchangeError::Undone(cause)),
            (Ok(()), Ok(ExchangeOutcome::Undone)) => Err(ExchangeError::Undone(io::Error::other(
                "the recovered database disappeared",
            ))),
            (moved, Err(unresolved)) => Err(ExchangeError::Unresolved {
                cause: moved
                    .err()
                    .unwrap_or_else(|| io::Error::other("unexpected files")),
                unresolved,
            }),
        }
    }

    fn move_files(&self, report: &str) -> io::Result<()> {
        write_new_synced_file(&self.report_path(), report.as_bytes())?;
        for suffix in &self.suffixes {
            let damaged = append_path_suffix(&self.db_path, suffix);
            restrict_to_owner(&damaged);
            rename_without_replacing(&damaged, &self.kept_file(suffix))?;
        }
        // The damaged files must have their new names on disk before their old
        // name is used again.
        sync_parent_dir(&self.db_path)?;
        rename_without_replacing(&recovered_file(&self.db_path), &self.db_path)
    }

    /// Brings the files into one of the two consistent states, depending on how
    /// far the exchange got. Decides everything before it changes anything.
    fn resolve(&self) -> Result<ExchangeOutcome, UnresolvedExchange> {
        let unresolved = |detail: String| UnresolvedExchange {
            db_path: self.db_path.clone(),
            detail,
        };
        let moves_back = match self.plan_undo() {
            Ok(Some(moves_back)) => moves_back,
            Ok(None) => {
                self.clean_up();
                return Ok(ExchangeOutcome::Completed);
            }
            Err(err) => return Err(unresolved(err.to_string())),
        };
        for (from, to) in &moves_back {
            rename_without_replacing(from, to).map_err(|err| unresolved(err.to_string()))?;
        }
        // It describes a recovery that did not happen.
        if let Err(err) = step().and_then(|()| remove_if_present(&self.report_path())) {
            tracing::warn!(error = %err, "could not remove the report of an undone recovery");
        }
        self.clean_up();
        Ok(ExchangeOutcome::Undone)
    }

    /// Returns the renames that put the damaged database back, or `None` when the
    /// recovered database is already in place.
    fn plan_undo(&self) -> io::Result<Option<Vec<(PathBuf, PathBuf)>>> {
        let main_in_place = is_present(&self.db_path)?;
        let main_kept = is_present(&self.kept_path())?;
        let recovered_waiting = is_present(&recovered_file(&self.db_path))?;
        if main_in_place && main_kept {
            if recovered_waiting {
                return Err(conflict(&self.kept_path(), &self.db_path));
            }
            return Ok(None);
        }
        if !main_in_place && !main_kept {
            return Err(missing(&self.kept_path()));
        }

        let mut kept_suffixes = Vec::new();
        for suffix in &self.suffixes {
            if is_present(&self.kept_file(suffix))? {
                kept_suffixes.push(*suffix);
            }
        }
        if kept_suffixes.is_empty() {
            // No file has moved.
            return Ok(Some(Vec::new()));
        }
        if main_in_place && !recovered_waiting {
            // Either the damaged database with some sidecars moved, or the
            // recovered one after somebody removed the kept main file. A WAL must
            // never be put next to a database that it does not belong to.
            return Err(missing(&recovered_file(&self.db_path)));
        }

        if main_in_place && MainFileId::read(&self.db_path)? != self.main_file {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "`{}` was changed or replaced, so the other files of the damaged database do not belong to it",
                    self.db_path.display()
                ),
            ));
        }

        let mut moves_back = Vec::new();
        // The main file first, for the reason given at `DATABASE_FILE_SUFFIXES`.
        for suffix in self.suffixes.iter().rev() {
            let place = append_path_suffix(&self.db_path, suffix);
            let kept = self.kept_file(suffix);
            match (kept_suffixes.contains(suffix), is_present(&place)?) {
                (true, true) => return Err(conflict(&kept, &place)),
                (true, false) => moves_back.push((kept, place)),
                (false, true) => {}
                // SQLite rebuilds the `-shm`; the others can hold messages.
                (false, false) if *suffix == "-shm" => {}
                (false, false) => return Err(missing(&kept)),
            }
        }
        Ok(Some(moves_back))
    }

    /// Removes the work folder and then the marker. If that fails, the next start
    /// finds the marker, sees that nothing has to move, and tries again.
    fn clean_up(&self) {
        let marker = marker_path(&self.db_path);
        let result = step()
            .and_then(|()| sync_parent_dir(&self.db_path))
            .and_then(|()| remove_work_dir(&self.db_path))
            .and_then(|()| step())
            .and_then(|()| remove_if_present(&marker));
        if let Err(err) = result {
            tracing::warn!(
                marker = %marker.display(),
                error = %err,
                "could not clean up after a database recovery; trying again at the next start"
            );
        }
    }

    fn write_marker(&self, work_dir: &WorkDir) -> io::Result<()> {
        let content = json!({
            "version": MARKER_VERSION,
            "stamp": self.stamp,
            "files": self.suffixes,
            "main_file": { "len": self.main_file.len, "modified": self.main_file.modified },
        });
        // Written elsewhere first, so that a marker is never incomplete.
        let draft = work_dir.path.join("marker");
        write_new_synced_file(&draft, content.to_string().as_bytes())?;
        step()?;
        std::fs::rename(&draft, marker_path(&self.db_path))?;
        sync_parent_dir(&self.db_path)
    }

    /// Reads the marker of an exchange that was not completed.
    fn from_marker(db_path: &Path) -> io::Result<Option<Self>> {
        let marker = marker_path(db_path);
        if !is_present(&marker)? {
            return Ok(None);
        }
        let content = std::fs::read(&marker)?;
        parse_marker(&content)
            .map(|(stamp, suffixes, main_file)| {
                Some(Self {
                    db_path: db_path.to_path_buf(),
                    stamp,
                    suffixes,
                    main_file,
                })
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("`{}` is not readable", marker.display()),
                )
            })
    }
}

fn parse_marker(content: &[u8]) -> Option<(String, Vec<&'static str>, MainFileId)> {
    let marker: Value = serde_json::from_slice(content).ok()?;
    let stamp = marker["stamp"].as_str()?;
    // The stamp becomes part of file names.
    let is_plain = |c: char| c.is_ascii_alphanumeric() || c == '.';
    if marker["version"] != MARKER_VERSION || stamp.is_empty() || !stamp.chars().all(is_plain) {
        return None;
    }
    let listed: Vec<&str> = marker["files"]
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    let suffixes: Vec<&'static str> = DATABASE_FILE_SUFFIXES
        .into_iter()
        .filter(|suffix| listed.contains(suffix))
        .collect();
    let main_file = MainFileId {
        len: marker["main_file"]["len"].as_u64()?,
        modified: marker["main_file"]["modified"].as_str()?.to_owned(),
    };
    (suffixes.len() == listed.len() && suffixes.contains(&""))
        .then(|| (stamp.to_owned(), suffixes, main_file))
}

/// Finishes or undoes an exchange that a crash interrupted.
///
/// The caller must hold the startup lock. Returns `None` when there was none.
pub(super) fn resolve_interrupted_exchange(
    db_path: &Path,
) -> Result<Option<ExchangeOutcome>, UnresolvedExchange> {
    let exchange = Exchange::from_marker(db_path).map_err(|err| UnresolvedExchange {
        db_path: db_path.to_path_buf(),
        detail: err.to_string(),
    })?;
    exchange.map(|exchange| exchange.resolve()).transpose()
}

/// Whether an exchange was interrupted. Errors count as yes.
pub(super) fn exchange_is_pending(db_path: &Path) -> bool {
    is_present(&marker_path(db_path)).unwrap_or(true)
}

/// Finds the newest damaged main file that an earlier recovery kept.
pub(super) fn newest_kept_database(db_path: &Path) -> io::Result<Option<PathBuf>> {
    let Some(name) = db_path.file_name() else {
        return Ok(None);
    };
    let mut prefix = name.to_os_string();
    prefix.push(KEPT_INFIX);
    let entries = match std::fs::read_dir(parent_dir(db_path)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut newest = None;
    for entry in entries {
        let name = entry?.file_name();
        let bytes = name.as_encoded_bytes();
        let is_main_file = bytes.starts_with(prefix.as_encoded_bytes())
            && !DATABASE_FILE_SUFFIXES
                .iter()
                .chain(&[REPORT_SUFFIX])
                .any(|suffix| !suffix.is_empty() && bytes.ends_with(suffix.as_bytes()));
        // The names contain the time, so they sort by age.
        if is_main_file && newest.as_ref().is_none_or(|newest| name > *newest) {
            newest = Some(name);
        }
    }
    Ok(newest.map(|name| parent_dir(db_path).join(name)))
}

/// Private folder for the copies made during a recovery, removed on drop.
///
/// Its name is fixed, so that the next start finds and removes what a killed
/// recovery left behind.
#[derive(Debug)]
pub(super) struct WorkDir {
    db_path: PathBuf,
    pub(super) path: PathBuf,
    keep: bool,
}

impl WorkDir {
    /// The caller must hold the startup lock, and no exchange may be pending.
    pub(super) fn create(db_path: &Path) -> io::Result<Self> {
        remove_work_dir(db_path)?;
        step()?;
        let path = work_dir_path(db_path);
        #[cfg(windows)]
        shale_store::windows_acl::create_private_dir(&path)?;
        #[cfg(not(windows))]
        {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(&path)?;
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
            path,
            keep: false,
        })
    }

    pub(super) fn recovered_file(&self) -> PathBuf {
        recovered_file(&self.db_path)
    }

    fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(err) = remove_work_dir(&self.db_path) {
            tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "failed to remove temporary database recovery folder"
            );
        }
    }
}

fn marker_path(db_path: &Path) -> PathBuf {
    append_path_suffix(db_path, MARKER_SUFFIX)
}

fn work_dir_path(db_path: &Path) -> PathBuf {
    append_path_suffix(db_path, WORK_DIR_SUFFIX)
}

fn recovered_file(db_path: &Path) -> PathBuf {
    work_dir_path(db_path).join(RECOVERED_FILE_NAME)
}

fn conflict(kept: &Path, place: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "the original `{}` belongs in the place of `{}`, but another file is there",
            kept.display(),
            place.display()
        ),
    )
}

fn missing(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("`{}` is missing", path.display()),
    )
}

/// Whether a regular file is at `path`. Anything else there is an error.
pub(super) fn is_present(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a regular file", path.display()),
        )),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

/// Makes a damaged database file readable only by the user before it is set
/// aside, because `Store::open` never sees it again. A failure is only logged:
/// it must not stop the recovery.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        if let Err(err) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "could not make the damaged database file readable only by its owner"
            );
        }
    }
    #[cfg(windows)]
    {
        if let Err(err) = shale_store::windows_acl::harden_private_file(path) {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "could not make the damaged database file readable only by its owner"
            );
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = path;
}

/// Renames a file, but fails if `to` exists. The startup lock keeps other Shale
/// processes from creating it in between.
fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    let result = step().and_then(|()| {
        if is_present(to)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        std::fs::rename(from, to)
    });
    result.map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("cannot move `{}`: {err}", from.display()),
        )
    })
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

pub(super) fn remove_work_dir(db_path: &Path) -> io::Result<()> {
    step()?;
    match std::fs::remove_dir_all(work_dir_path(db_path)) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

fn write_new_synced_file(path: &Path, content: &[u8]) -> io::Result<()> {
    step()?;
    #[cfg(windows)]
    let mut file = shale_store::windows_acl::create_new_private_file(path, false)?;
    #[cfg(not(windows))]
    let mut file = {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        options.open(path)?
    };
    file.write_all(content)?;
    file.sync_all()
}

fn sync_file(path: &Path) -> io::Result<()> {
    // Windows only flushes files that are open for writing.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
}

/// Makes the renames in the folder of `db_path` survive a power cut.
fn sync_parent_dir(db_path: &Path) -> io::Result<()> {
    // Windows cannot open a folder as a file; NTFS journals renames itself.
    if !cfg!(unix) {
        return Ok(());
    }
    match std::fs::File::open(parent_dir(db_path))?.sync_all() {
        // Some file systems, mostly on networks, do not support this.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}
