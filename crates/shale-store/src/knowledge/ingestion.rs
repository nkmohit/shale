//! Safe folder traversal, symlink-protected file reads, scoped ignore rules, and text extraction.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use shale_core::{KnowledgeSkipReason, KnowledgeSkippedFile};

use crate::error::StoreResult;

use super::security::is_sensitive_file_name;
use super::{
    MAX_IGNORE_FILE_BYTES, MAX_IGNORE_RULES, MAX_WALK_DEPTH, MAX_WALK_DIRS, MAX_WALK_FILES,
    SKIPPED_DIRS, TEXT_EXTENSIONS,
};

// ---------------------------------------------------------------------------
// Directory walker, binary filter, and pure-Rust PDF text-stream extraction
// ---------------------------------------------------------------------------

/// Recognized document format classified by lowercase file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileFormat {
    PlainText,
    Html,
    Xml,
    Csv,
    Tsv,
    Pdf,
    Docx,
    Epub,
}

impl FileFormat {
    pub(super) fn from_extension(ext_lower: &str) -> Option<Self> {
        match ext_lower {
            "pdf" => Some(Self::Pdf),
            "docx" => Some(Self::Docx),
            "epub" => Some(Self::Epub),
            "html" | "htm" => Some(Self::Html),
            "xml" => Some(Self::Xml),
            "csv" => Some(Self::Csv),
            "tsv" => Some(Self::Tsv),
            other if TEXT_EXTENSIONS.contains(&other) => Some(Self::PlainText),
            _ => None,
        }
    }

    /// Extractor version prefix prepended to the stored content hash so unchanged
    /// files on disk are re-indexed automatically when their extractor changes.
    pub(super) const fn hash_prefix(self) -> &'static str {
        match self {
            Self::Pdf => "pdf2-",
            Self::Html => "html1-",
            Self::Xml => "xml1-",
            Self::Csv => "csv1-",
            Self::Tsv => "tsv1-",
            Self::Docx => "docx1-",
            Self::Epub => "epub1-",
            Self::PlainText => "",
        }
    }
}

pub(super) struct DiscoveredFile {
    pub(super) path: PathBuf,
    /// Forward-slash-normalized path below the root.
    pub(super) relative_path: String,
    pub(super) format: FileFormat,
}

/// Result of a folder walk, including the parts of the tree it did not see.
#[derive(Default)]
pub(super) struct FolderWalk {
    /// Candidate files in sorted path order.
    pub(super) files: Vec<DiscoveredFile>,
    /// Files and directories the walk could not take in, with the reason.
    pub(super) skipped: Vec<KnowledgeSkippedFile>,
    /// Relative paths of directories (`""` is the root) whose subtree was not fully
    /// listed: unreadable, beyond a walk limit, or with unknown ignore rules. A
    /// file missing from `files` below one of these is not known to be gone.
    pub(super) unlisted_dirs: HashSet<String>,
    /// Device of every directory that was there when the walk reached it, or `None`
    /// if the directory had vanished between its parent's listing and that moment.
    seen_dirs: HashMap<String, Option<u64>>,
    /// Whether the walk stopped at the file or directory limit.
    pub(super) truncated: bool,
}

impl FolderWalk {
    fn skip(&mut self, relative_path: String, reason: KnowledgeSkipReason) {
        self.skipped.push(KnowledgeSkippedFile {
            relative_path,
            reason,
            earlier_passages_kept: false,
        });
    }

    fn mark_unreadable(&mut self, dir_rel: String) {
        let shown = if dir_rel.is_empty() { "." } else { &dir_rel };
        self.skip(format!("{shown}/"), KnowledgeSkipReason::Unreadable);
        self.unlisted_dirs.insert(dir_rel);
    }

    /// Records a directory that failed with `err` after its parent had listed it.
    fn mark_failed(&mut self, dir_rel: String, err: &std::io::Error) {
        if is_missing(err) {
            self.seen_dirs.insert(dir_rel, None);
        } else {
            self.mark_unreadable(dir_rel);
        }
    }

    /// Whether `rel_path` lies below a directory that was not fully listed.
    pub(super) fn is_below_unlisted_dir(&self, rel_path: &str) -> bool {
        ancestor_dirs(rel_path).any(|dir| self.unlisted_dirs.contains(dir))
    }

    /// Whether `rel_path` lies below a directory that vanished during the walk.
    pub(super) fn is_below_vanished_dir(&self, rel_path: &str) -> bool {
        ancestor_dirs(rel_path).any(|dir| self.seen_dirs.get(dir) == Some(&None))
    }

    /// Whether "not found" for a file in `dir_rel` proves that the user deleted it.
    ///
    /// A disconnected drive or network share gives the same error, so the directory
    /// must be listable now and still be on the device the walk saw. A directory
    /// that itself is gone counts as deleted only if this run never saw it and its
    /// parent passes the same check. One that vanished during the run may come
    /// back, and the next run decides about it.
    pub(super) fn absence_proves_deletion(&self, root: &Path, dir_rel: &str) -> bool {
        let dir = if dir_rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(dir_rel)
        };
        let seen_device = self.seen_dirs.get(dir_rel);
        match fs::read_dir(&dir) {
            Ok(mut entries) => {
                !matches!(entries.next(), Some(Err(_)))
                    && seen_device.is_none_or(|device| {
                        device.is_some()
                            && *device == DirIdentity::of(&dir).ok().map(|id| id.device)
                    })
            }
            Err(err) if is_missing(&err) && seen_device.is_none() && !dir_rel.is_empty() => {
                self.absence_proves_deletion(root, parent_dir(dir_rel))
            }
            Err(_) => false,
        }
    }
}

/// Relative path of the directory that holds `rel_path` (`""` is the root).
pub(super) fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Relative paths of all directories above `rel_path`, ending with the root `""`.
pub(super) fn ancestor_dirs(rel_path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(parent_dir(rel_path)), |dir| {
        (!dir.is_empty()).then(|| parent_dir(dir))
    })
}

/// Tells a directory apart from another one that appears at the same path, such as
/// the empty mount point that stays behind when a drive is unmounted.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct DirIdentity {
    device: u64,
    file: u64,
}

impl DirIdentity {
    pub(super) fn of(path: &Path) -> std::io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(Self::from_metadata(&meta))
    }

    #[cfg(unix)]
    fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: meta.dev(),
            file: meta.ino(),
        }
    }

    /// The standard library has no stable access to the volume serial number and
    /// file index, so the creation time has to stand in for them.
    #[cfg(windows)]
    fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::windows::fs::MetadataExt;
        Self {
            device: 0,
            file: meta.creation_time(),
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn from_metadata(_meta: &fs::Metadata) -> Self {
        Self { device: 0, file: 0 }
    }
}

/// Identifies the volume that holds `path`, to notice that another one is mounted
/// there. `None` if it cannot be determined.
#[cfg(not(windows))]
pub(super) fn volume_id(path: &Path) -> Option<u64> {
    DirIdentity::of(path).ok().map(|id| id.device)
}

/// The standard library has no stable access to the volume serial number, so the
/// creation time of the drive or share root stands in for it. FAT volumes have none.
#[cfg(windows)]
pub(super) fn volume_id(path: &Path) -> Option<u64> {
    let volume_root = path.ancestors().last()?;
    DirIdentity::of(volume_root).ok().map(|id| id.file)
}

/// Creation time of a folder in nanoseconds since 1970, or `None` if the file system
/// does not record it. FAT volumes report a fixed date around 1980 for their root,
/// which would make all of them look like the same folder.
pub(super) fn folder_created(path: &Path) -> Option<u64> {
    const START_OF_1981: std::time::Duration = std::time::Duration::from_secs(347_155_200);
    let created = fs::symlink_metadata(path).ok()?.created().ok()?;
    let since_epoch = created.duration_since(std::time::UNIX_EPOCH).ok()?;
    (since_epoch >= START_OF_1981)
        .then(|| u64::try_from(since_epoch.as_nanos()).ok())
        .flatten()
}

pub(super) struct ExistingDoc {
    pub(super) id: String,
    pub(super) content_hash: String,
    pub(super) byte_size: i64,
    pub(super) modified_unix: i64,
    pub(super) has_matching_semantic: bool,
    /// Stored chunks with / without a vector for the requested semantic model
    /// (both zero when indexing without an embedder).
    pub(super) semantic_chunks: usize,
    pub(super) missing_semantic_chunks: usize,
}

pub(super) struct PendingDoc {
    pub(super) id: String,
    pub(super) relative_path: String,
    pub(super) content_hash: String,
    pub(super) byte_size: i64,
    pub(super) modified_unix: i64,
    pub(super) line_count: i64,
    pub(super) chunks: Vec<PreparedChunk>,
}

pub(super) struct PreparedChunk {
    pub(super) id: String,
    pub(super) start_line: usize,
    pub(super) end_line: usize,
    pub(super) content: String,
    pub(super) vector_blob: Vec<u8>,
    pub(super) semantic_vector_blob: Option<Vec<u8>>,
    pub(super) semantic_model: Option<String>,
}

/// Lists the files to index. The result is incomplete if `is_cancelled` returned `true`.
pub(super) fn walk_indexable_files(
    root: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> StoreResult<FolderWalk> {
    walk_indexable_files_with_limits(root, MAX_WALK_DEPTH, MAX_WALK_FILES, is_cancelled)
}

pub(super) fn walk_indexable_files_with_limits(
    root: &Path,
    max_depth: usize,
    max_files: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> StoreResult<FolderWalk> {
    let mut stack: Vec<(PathBuf, usize, Rc<Vec<IgnoreRule>>)> =
        vec![(root.to_path_buf(), 0, Rc::new(Vec::new()))];
    let mut walk = FolderWalk::default();
    let mut dirs_visited: usize = 0;

    while let Some((dir, depth, inherited_rules)) = stack.pop() {
        // The caller discards the walk of a cancelled run, so its gaps are not recorded.
        if is_cancelled() {
            break;
        }
        if walk.files.len() >= max_files || dirs_visited >= MAX_WALK_DIRS {
            walk.truncated = true;
            for (unvisited, _, _) in stack.iter().chain([&(dir, depth, inherited_rules)]) {
                walk.unlisted_dirs
                    .insert(normalize_relative_path(root, unvisited).unwrap_or_default());
            }
            break;
        }
        dirs_visited += 1;
        let dir_rel = normalize_relative_path(root, &dir).unwrap_or_default();

        // Re-verify the directory itself is a real non-symlink directory within root.
        let dir_meta = match fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(err) => {
                walk.mark_failed(dir_rel, &err);
                continue;
            }
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            continue;
        }
        let canonical_dir = match fs::canonicalize(&dir) {
            Ok(canonical) => canonical,
            Err(err) => {
                walk.mark_failed(dir_rel, &err);
                continue;
            }
        };
        if !canonical_dir.starts_with(root) || canonical_dir != dir {
            continue;
        }

        let device = DirIdentity::from_metadata(&dir_meta).device;
        walk.seen_dirs.insert(dir_rel.clone(), Some(device));

        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Without the root there is nothing to index. Fail loudly instead of
            // reporting an empty folder.
            Err(err) if dir_rel.is_empty() => return Err(err.into()),
            Err(err) => {
                walk.mark_failed(dir_rel, &err);
                continue;
            }
        };
        let active_rules = match load_scoped_ignore_rules(root, &dir, &dir_rel, &inherited_rules) {
            Ok(rules) => rules,
            Err(ignore_name) => {
                walk.skip(
                    join_relative(&dir_rel, ignore_name),
                    KnowledgeSkipReason::IgnoreFileUnavailable,
                );
                walk.unlisted_dirs.insert(dir_rel);
                continue;
            }
        };
        let mut listing_failed = false;
        let mut child_dirs = Vec::new();
        let mut child_files = Vec::new();

        for entry in entries {
            let Ok(entry) = entry else {
                listing_failed = true;
                // A failed listing may keep returning the same error forever.
                break;
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(err) => {
                    listing_failed |= !is_missing(&err);
                    continue;
                }
            };
            // Never follow symlinks (prevents directory loops and root escape).
            if file_type.is_symlink() {
                continue;
            }
            let file_name = entry.file_name();
            // The rules below also apply to a name that is not valid Unicode, so that
            // only files the user would expect in the index are reported.
            let lossy_name = file_name.to_string_lossy();
            let is_valid_name = file_name.to_str().is_some();
            // Before macOS 14, iCloud Drive replaces an evicted `notes.md` with a
            // hidden `.notes.md.icloud`.
            let evicted_name = lossy_name
                .strip_prefix('.')
                .and_then(|name| name.strip_suffix(".icloud"))
                .filter(|_| file_type.is_file());
            let name_str = evicted_name.unwrap_or(&lossy_name);
            let entry_path = entry.path();
            let rel_path = join_relative(&dir_rel, name_str);

            if file_type.is_dir() {
                if name_str.starts_with('.') || SKIPPED_DIRS.contains(&name_str) {
                    continue;
                }
                if is_ignored_by_rules(&active_rules, &rel_path, true) {
                    continue;
                }
                if !is_valid_name {
                    walk.skip(format!("{rel_path}/"), KnowledgeSkipReason::UnsupportedName);
                } else if depth >= max_depth {
                    walk.skip(format!("{rel_path}/"), KnowledgeSkipReason::TooDeep);
                } else {
                    child_dirs.push(entry_path);
                }
            } else if file_type.is_file() {
                if name_str.starts_with('.') || is_sensitive_file_name(name_str) {
                    continue;
                }
                if is_ignored_by_rules(&active_rules, &rel_path, false) {
                    continue;
                }
                let Some(ext) = Path::new(name_str).extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let ext_lower = ext.to_ascii_lowercase();
                let Some(format) = FileFormat::from_extension(&ext_lower) else {
                    continue;
                };
                if !is_valid_name {
                    walk.skip(rel_path, KnowledgeSkipReason::UnsupportedName);
                } else if evicted_name.is_some() {
                    walk.skip(rel_path, KnowledgeSkipReason::OnlineOnly);
                } else {
                    child_files.push(DiscoveredFile {
                        path: entry_path,
                        relative_path: rel_path,
                        format,
                    });
                }
            }
        }

        // Deterministic traversal order even when hitting max_files.
        child_files.sort_by(|a, b| a.path.cmp(&b.path));
        let remaining = max_files - walk.files.len();
        if child_files.len() > remaining {
            child_files.truncate(remaining);
            walk.truncated = true;
            walk.unlisted_dirs.insert(dir_rel.clone());
        }
        walk.files.append(&mut child_files);
        if listing_failed {
            walk.mark_unreadable(dir_rel);
        }

        child_dirs.sort();
        for d in child_dirs.into_iter().rev() {
            stack.push((d, depth + 1, Rc::clone(&active_rules)));
        }
    }

    walk.files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(walk)
}

/// Whether an I/O error means that the path no longer exists.
pub(super) fn is_missing(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Whether a previously indexed file is still a regular file as far as we can
/// tell. Access errors count as present: they do not prove a deletion.
pub(super) fn may_still_exist(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => meta.is_file(),
        Err(err) => !is_missing(&err),
    }
}

// ---------------------------------------------------------------------------
// Online-only cloud placeholders (OneDrive Files On-Demand, iCloud Drive)
// ---------------------------------------------------------------------------

/// Whether Windows file attributes mark a file whose content is not stored
/// locally, so that reading it would download it.
#[cfg(any(windows, test))]
pub(super) fn windows_attributes_are_online_only(attributes: u32) -> bool {
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    attributes
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
}

/// Whether macOS `st_flags` mark a "dataless" file, such as one that iCloud
/// Drive evicted, so that reading it would download it.
#[cfg(any(target_os = "macos", test))]
pub(super) fn macos_flags_are_online_only(st_flags: u32) -> bool {
    const SF_DATALESS: u32 = 0x4000_0000;
    st_flags & SF_DATALESS != 0
}

#[cfg(windows)]
fn is_online_only(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    windows_attributes_are_online_only(meta.file_attributes())
}

#[cfg(target_os = "macos")]
fn is_online_only(meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    macos_flags_are_online_only(meta.st_flags())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn is_online_only(_meta: &fs::Metadata) -> bool {
    false
}

/// Checks everything about a file that its metadata alone can rule out, including
/// that reading it would download it.
fn check_metadata(meta: &fs::Metadata, max_bytes: u64) -> Result<(), KnowledgeSkipReason> {
    if !meta.is_file() {
        Err(KnowledgeSkipReason::Unreadable)
    } else if meta.len() == 0 {
        Err(KnowledgeSkipReason::Empty)
    } else if meta.len() > max_bytes {
        Err(KnowledgeSkipReason::TooLarge)
    } else if is_online_only(meta) {
        Err(KnowledgeSkipReason::OnlineOnly)
    } else {
        Ok(())
    }
}

/// Checks whether a file could be indexed without opening it.
pub(super) fn check_indexable_without_reading(
    path: &Path,
    max_bytes: u64,
) -> Result<(), KnowledgeSkipReason> {
    let meta = fs::symlink_metadata(path).map_err(|_| KnowledgeSkipReason::Unreadable)?;
    check_metadata(&meta, max_bytes)
}

// ---------------------------------------------------------------------------
// Symlink-safe & TOCTOU-hardened file reading
// ---------------------------------------------------------------------------

pub(super) fn has_symlink_ancestor(canonical_root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(canonical_root) else {
        return true;
    };
    let mut current = canonical_root.to_path_buf();
    for comp in rel.components() {
        current.push(comp);
        let Ok(meta) = fs::symlink_metadata(&current) else {
            return true;
        };
        if meta.file_type().is_symlink() {
            return true;
        }
    }
    false
}

pub(super) fn metadata_modified_unix(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// Safely inspects a regular file's `(byte_size, modified_unix)` guaranteed to
/// reside inside `canonical_root` without following symlinks or reading bytes.
pub(super) fn stat_file_safely_within_root(
    canonical_root: &Path,
    file_path: &Path,
    max_bytes: u64,
) -> Option<(i64, i64)> {
    if has_symlink_ancestor(canonical_root, file_path) {
        return None;
    }

    let lstat_meta = fs::symlink_metadata(file_path).ok()?;
    if lstat_meta.file_type().is_symlink() || !lstat_meta.is_file() {
        return None;
    }
    let declared_size = lstat_meta.len();
    if declared_size == 0 || declared_size > max_bytes {
        return None;
    }

    let canonical_file = fs::canonicalize(file_path).ok()?;
    if !canonical_file.starts_with(canonical_root) || canonical_file != file_path {
        return None;
    }

    let byte_size = i64::try_from(declared_size).ok()?;
    let modified_unix = metadata_modified_unix(&lstat_meta);
    Some((byte_size, modified_unix))
}

/// Safely reads a regular file guaranteed to reside inside `canonical_root`
/// without following symlinks at any path component or during `open`. Never
/// downloads an online-only file. The error says why the file was not read.
pub(super) fn read_file_safely_within_root(
    canonical_root: &Path,
    file_path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, fs::Metadata), KnowledgeSkipReason> {
    use KnowledgeSkipReason::{Empty, TooLarge, Unreadable};

    if has_symlink_ancestor(canonical_root, file_path) {
        return Err(Unreadable);
    }

    let lstat_meta = fs::symlink_metadata(file_path).map_err(|_| Unreadable)?;
    check_metadata(&lstat_meta, max_bytes)?;

    let canonical_file = fs::canonicalize(file_path).map_err(|_| Unreadable)?;
    if !canonical_file.starts_with(canonical_root) || canonical_file != file_path {
        return Err(Unreadable);
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = crate::db::o_nofollow_flag() | crate::db::o_nonblock_flag();
        if flags != 0 {
            opts.custom_flags(flags);
        }
    }
    let file = opts.open(file_path).map_err(|_| Unreadable)?;

    // Verify open file descriptor via fstat to prevent TOCTOU swaps.
    let fd_meta = file.metadata().map_err(|_| Unreadable)?;
    check_metadata(&fd_meta, max_bytes)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lstat_meta.dev() != fd_meta.dev() || lstat_meta.ino() != fd_meta.ino() {
            return Err(Unreadable);
        }
    }

    let mut bytes = Vec::with_capacity(usize::try_from(fd_meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| Unreadable)?;
    if bytes.is_empty() {
        return Err(Empty);
    }
    if (bytes.len() as u64) > max_bytes {
        return Err(TooLarge);
    }

    Ok((bytes, fd_meta))
}

#[derive(Debug, Clone)]
pub(super) struct IgnoreRule {
    pub(super) base_dir: String,
    pub(super) pattern: String,
    pub(super) negated: bool,
    pub(super) dir_only: bool,
    pub(super) anchored: bool,
}

impl IgnoreRule {
    fn matches(&self, rel_path: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let scoped = if self.base_dir.is_empty() {
            rel_path
        } else if let Some(rest) = rel_path.strip_prefix(&self.base_dir)
            && let Some(stripped) = rest.strip_prefix('/')
        {
            stripped
        } else {
            return false;
        };

        if self.anchored {
            glob_match_path(&self.pattern, scoped)
        } else {
            let basename = scoped.rsplit('/').next().unwrap_or(scoped);
            glob_match_segment(&self.pattern, basename)
        }
    }
}

/// Ignore rules that apply in `dir`. Fails with the name of an ignore file that
/// exists but is online-only or unreadable: without its rules, files that the user
/// excluded could be indexed and sent to a model.
pub(super) fn load_scoped_ignore_rules(
    canonical_root: &Path,
    dir: &Path,
    rel_dir: &str,
    inherited: &Rc<Vec<IgnoreRule>>,
) -> Result<Rc<Vec<IgnoreRule>>, &'static str> {
    let mut loaded: Option<Vec<IgnoreRule>> = None;
    for ignore_name in [".gitignore", ".shaleignore"] {
        let ignore_path = on_disk_path(dir, ignore_name);
        let bytes =
            match read_file_safely_within_root(canonical_root, &ignore_path, MAX_IGNORE_FILE_BYTES)
            {
                Ok((bytes, _)) => bytes,
                Err(reason) => {
                    // `.name.icloud` is how macOS before 14 marks an evicted file.
                    let is_evicted =
                        || may_still_exist(&dir.join(format!(".{ignore_name}.icloud")));
                    if reason.is_temporary() && (may_still_exist(&ignore_path) || is_evicted()) {
                        return Err(ignore_name);
                    }
                    continue;
                }
            };
        let Ok(content) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let rules = loaded.get_or_insert_with(|| inherited.as_ref().clone());
        parse_ignore_rules(rel_dir, content, rules);
    }

    Ok(match loaded {
        Some(rules) => Rc::new(rules),
        None => Rc::clone(inherited),
    })
}

/// Path of the file that `name` opens in the canonical directory `dir`, spelled as on
/// disk. A file system that ignores case also opens `.GitIgnore` as `.gitignore`, and
/// the safe reader rejects any path that is not in its canonical spelling.
fn on_disk_path(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let is_symlink = fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink());
    if is_symlink {
        return path;
    }
    match fs::canonicalize(&path) {
        Ok(canonical)
            if canonical.parent() == Some(dir)
                && canonical
                    .file_name()
                    .is_some_and(|on_disk| on_disk.eq_ignore_ascii_case(name)) =>
        {
            canonical
        }
        _ => path,
    }
}

pub(super) fn parse_ignore_rules(base_dir: &str, content: &str, out: &mut Vec<IgnoreRule>) {
    for raw_line in content.lines() {
        if out.len() >= MAX_IGNORE_RULES {
            break;
        }
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = strip_trailing_unescaped_spaces(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let (negated, after_bang) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest)
        } else if let Some(rest) = trimmed.strip_prefix("\\!") {
            (false, rest)
        } else if let Some(rest) = trimmed.strip_prefix("\\#") {
            (false, rest)
        } else {
            (false, trimmed)
        };

        if after_bang.is_empty() {
            continue;
        }

        let (dir_only, without_trailing_slash) = if after_bang.ends_with('/') {
            (true, after_bang.trim_end_matches('/'))
        } else {
            (false, after_bang)
        };

        if without_trailing_slash.is_empty() {
            continue;
        }

        let (anchored, clean_pattern) =
            if let Some(stripped) = without_trailing_slash.strip_prefix('/') {
                (true, stripped)
            } else if without_trailing_slash.contains('/') {
                (true, without_trailing_slash)
            } else {
                (false, without_trailing_slash)
            };

        if clean_pattern.is_empty() {
            continue;
        }

        out.push(IgnoreRule {
            base_dir: base_dir.to_owned(),
            pattern: clean_pattern.to_owned(),
            negated,
            dir_only,
            anchored,
        });
    }
}

pub(super) fn strip_trailing_unescaped_spaces(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0usize;
        let mut idx = end - 1;
        while idx > 0 && bytes[idx - 1] == b'\\' {
            backslashes += 1;
            idx -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &s[..end]
}

pub(super) fn is_ignored_by_rules(rules: &[IgnoreRule], rel_path: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.matches(rel_path, is_dir) {
            ignored = !rule.negated;
        }
    }
    ignored
}

pub(super) fn glob_match_path(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    let p_len = pat_segs.len();
    let s_len = path_segs.len();

    let mut dp = vec![vec![false; s_len + 1]; p_len + 1];
    dp[0][0] = true;

    for pi in 0..p_len {
        if pat_segs[pi] == "**" {
            for si in 0..=s_len {
                if dp[pi][si] {
                    dp[pi + 1][si] = true;
                }
                if si < s_len && (dp[pi][si] || dp[pi + 1][si]) {
                    dp[pi + 1][si + 1] = true;
                }
            }
        } else {
            for si in 0..s_len {
                if dp[pi][si] && glob_match_segment(pat_segs[pi], path_segs[si]) {
                    dp[pi + 1][si + 1] = true;
                }
            }
        }
    }

    dp[p_len][s_len]
}

#[derive(Debug, Clone)]
pub(super) enum GlobAtom {
    Star,
    Question,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

pub(super) fn parse_glob_atoms(pattern: &str) -> Vec<GlobAtom> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut atoms = Vec::with_capacity(chars.len());
    let mut i = 0usize;

    while i < chars.len() {
        match chars[i] {
            '*' => {
                if !matches!(atoms.last(), Some(GlobAtom::Star)) {
                    atoms.push(GlobAtom::Star);
                }
                i += 1;
            }
            '?' => {
                atoms.push(GlobAtom::Question);
                i += 1;
            }
            '\\' => {
                if let Some(&next) = chars.get(i + 1) {
                    atoms.push(GlobAtom::Literal(next));
                    i += 2;
                } else {
                    atoms.push(GlobAtom::Literal('\\'));
                    i += 1;
                }
            }
            '[' => {
                if let Some((atom, next_i)) = parse_char_class(&chars, i) {
                    atoms.push(atom);
                    i = next_i;
                } else {
                    atoms.push(GlobAtom::Literal('['));
                    i += 1;
                }
            }
            c => {
                atoms.push(GlobAtom::Literal(c));
                i += 1;
            }
        }
    }

    atoms
}

pub(super) fn parse_char_class(chars: &[char], start: usize) -> Option<(GlobAtom, usize)> {
    let mut i = start + 1;
    if i >= chars.len() {
        return None;
    }
    let negated = matches!(chars[i], '!' | '^');
    if negated {
        i += 1;
    }
    let mut ranges = Vec::new();
    let mut closed = false;

    while i < chars.len() {
        if chars[i] == ']' && !ranges.is_empty() {
            closed = true;
            i += 1;
            break;
        }
        let ch = chars[i];
        if chars.get(i + 1) == Some(&'-')
            && let Some(&end_ch) = chars.get(i + 2)
            && end_ch != ']'
        {
            ranges.push((ch.min(end_ch), ch.max(end_ch)));
            i += 3;
        } else {
            ranges.push((ch, ch));
            i += 1;
        }
    }

    if closed {
        Some((GlobAtom::Class { negated, ranges }, i))
    } else {
        None
    }
}

pub(super) fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let atoms = parse_glob_atoms(pattern);
    let text_chars: Vec<char> = text.chars().collect();
    let m = text_chars.len();

    let mut prev = vec![false; m + 1];
    let mut curr = vec![false; m + 1];
    prev[0] = true;

    for atom in &atoms {
        curr.fill(false);
        match atom {
            GlobAtom::Star => {
                let mut seen_true = false;
                for j in 0..=m {
                    if prev[j] {
                        seen_true = true;
                    }
                    curr[j] = seen_true;
                }
            }
            GlobAtom::Question => {
                for j in 0..m {
                    if prev[j] {
                        curr[j + 1] = true;
                    }
                }
            }
            GlobAtom::Literal(expected) => {
                for j in 0..m {
                    if prev[j] && text_chars[j] == *expected {
                        curr[j + 1] = true;
                    }
                }
            }
            GlobAtom::Class { negated, ranges } => {
                for j in 0..m {
                    if prev[j] {
                        let ch = text_chars[j];
                        let in_set = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                        if in_set != *negated {
                            curr[j + 1] = true;
                        }
                    }
                }
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[m]
}

fn join_relative(dir_rel: &str, name: &str) -> String {
    if dir_rel.is_empty() {
        name.to_owned()
    } else {
        format!("{dir_rel}/{name}")
    }
}

fn normalize_relative_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_str()?;
        if !s.is_empty() {
            parts.push(s);
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Decodes a non-PDF document with the same rules as chat attachments. Fails for
/// binary payloads and for files without any visible text.
pub(super) fn extract_plain_text(
    bytes: &[u8],
) -> Result<shale_core::DecodedText, KnowledgeSkipReason> {
    // `read_file_safely_within_root` returns whole files only, never a prefix.
    let decoded =
        shale_core::decode_text_bytes(bytes, false).map_err(|_| KnowledgeSkipReason::Binary)?;
    if decoded.text.trim().is_empty() {
        Err(KnowledgeSkipReason::Empty)
    } else {
        Ok(decoded)
    }
}
