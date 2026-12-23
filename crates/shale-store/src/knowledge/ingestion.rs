//! Safe folder traversal, symlink-protected file reads, scoped ignore rules, and text extraction.

use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use shale_core::KnowledgeSkipReason;

use crate::error::StoreResult;

use super::security::is_sensitive_file_name;
use super::{
    MAX_IGNORE_FILE_BYTES, MAX_IGNORE_RULES, MAX_WALK_DEPTH, MAX_WALK_DIRS, MAX_WALK_FILES,
    SKIPPED_DIRS, TEXT_EXTENSIONS,
};

// ---------------------------------------------------------------------------
// Directory walker, binary filter, and pure-Rust PDF text-stream extraction
// ---------------------------------------------------------------------------

pub(super) struct DiscoveredFile {
    pub(super) path: PathBuf,
    pub(super) is_pdf: bool,
}

/// Result of a folder walk, including the parts of the tree it did not see.
#[derive(Default)]
pub(super) struct FolderWalk {
    /// Candidate files in sorted path order.
    pub(super) files: Vec<DiscoveredFile>,
    /// Relative paths of directories that could not be listed (`""` is the root).
    pub(super) unreadable_dirs: Vec<String>,
    /// Relative paths of directories whose subtree was not fully listed, either
    /// unreadable or beyond a walk limit. A file missing from `files` below one
    /// of these is not known to be gone.
    pub(super) unlisted_dirs: HashSet<String>,
    /// Whether the walk stopped at the file or directory limit.
    pub(super) truncated: bool,
}

impl FolderWalk {
    fn mark_unreadable(&mut self, dir_rel: String) {
        self.unlisted_dirs.insert(dir_rel.clone());
        self.unreadable_dirs.push(dir_rel);
    }

    /// Whether `rel_path` lies below a directory that was not fully listed.
    pub(super) fn is_below_unlisted_dir(&self, rel_path: &str) -> bool {
        let mut current = rel_path;
        while let Some(slash) = current.rfind('/') {
            current = &current[..slash];
            if self.unlisted_dirs.contains(current) {
                return true;
            }
        }
        self.unlisted_dirs.contains("")
    }
}

pub(super) struct ExistingDoc {
    pub(super) id: String,
    pub(super) content_hash: String,
    pub(super) byte_size: i64,
    pub(super) modified_unix: i64,
    pub(super) has_matching_semantic: bool,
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

pub(super) fn walk_indexable_files(root: &Path) -> StoreResult<FolderWalk> {
    walk_indexable_files_with_limits(root, MAX_WALK_DEPTH, MAX_WALK_FILES)
}

pub(super) fn walk_indexable_files_with_limits(
    root: &Path,
    max_depth: usize,
    max_files: usize,
) -> StoreResult<FolderWalk> {
    let mut stack: Vec<(PathBuf, usize, Rc<Vec<IgnoreRule>>)> =
        vec![(root.to_path_buf(), 0, Rc::new(Vec::new()))];
    let mut walk = FolderWalk::default();
    let mut dirs_visited: usize = 0;

    while let Some((dir, depth, inherited_rules)) = stack.pop() {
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
                if !is_missing(&err) {
                    walk.mark_unreadable(dir_rel);
                }
                continue;
            }
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            continue;
        }
        let canonical_dir = match fs::canonicalize(&dir) {
            Ok(canonical) => canonical,
            Err(err) => {
                if !is_missing(&err) {
                    walk.mark_unreadable(dir_rel);
                }
                continue;
            }
        };
        if !canonical_dir.starts_with(root) || canonical_dir != dir {
            continue;
        }

        let active_rules = load_scoped_ignore_rules(root, &dir, &dir_rel, &inherited_rules);

        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Without the root there is nothing to index. Fail loudly instead of
            // reporting an empty folder.
            Err(err) if dir_rel.is_empty() => return Err(err.into()),
            Err(err) => {
                if !is_missing(&err) {
                    walk.mark_unreadable(dir_rel);
                }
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
            let Some(name_str) = file_name.to_str() else {
                continue;
            };
            let entry_path = entry.path();
            let Some(rel_path) = normalize_relative_path(root, &entry_path) else {
                continue;
            };

            if file_type.is_dir() {
                if depth >= max_depth {
                    continue;
                }
                if name_str.starts_with('.') || SKIPPED_DIRS.contains(&name_str) {
                    continue;
                }
                if is_ignored_by_rules(&active_rules, &rel_path, true) {
                    continue;
                }
                child_dirs.push(entry_path);
            } else if file_type.is_file() {
                if name_str.starts_with('.') || is_sensitive_file_name(name_str) {
                    continue;
                }
                if is_ignored_by_rules(&active_rules, &rel_path, false) {
                    continue;
                }
                let Some(ext) = entry_path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let ext_lower = ext.to_ascii_lowercase();
                if ext_lower == "pdf" {
                    child_files.push(DiscoveredFile {
                        path: entry_path,
                        is_pdf: true,
                    });
                } else if TEXT_EXTENSIONS.contains(&ext_lower.as_str()) {
                    child_files.push(DiscoveredFile {
                        path: entry_path,
                        is_pdf: false,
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
fn is_missing(err: &std::io::Error) -> bool {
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

/// Checks everything about a file that its metadata alone can rule out.
fn check_metadata(meta: &fs::Metadata, max_bytes: u64) -> Result<(), KnowledgeSkipReason> {
    if !meta.is_file() {
        Err(KnowledgeSkipReason::Unreadable)
    } else if meta.len() == 0 {
        Err(KnowledgeSkipReason::Empty)
    } else if meta.len() > max_bytes {
        Err(KnowledgeSkipReason::TooLarge)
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
    check_metadata(&meta, max_bytes)?;
    if is_online_only(&meta) {
        return Err(KnowledgeSkipReason::OnlineOnly);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Symlink-safe & TOCTOU-hardened file reading
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub(super) fn unix_o_nofollow_flag() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        )
    ))]
    {
        0o100_000
    }
    #[cfg(all(
        any(target_os = "linux", target_os = "android"),
        not(any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "m68k",
            target_arch = "powerpc",
            target_arch = "powerpc64"
        ))
    ))]
    {
        0o400_000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "android"
    )))]
    {
        0
    }
}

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
/// without following symlinks at any path component or during `open`.
///
/// This downloads online-only files. It is meant for ignore files, whose rules
/// must apply even when only a cloud copy is left; documents go through
/// [`read_document_within_root`].
pub(super) fn read_file_safely_within_root(
    canonical_root: &Path,
    file_path: &Path,
    max_bytes: u64,
) -> Option<(Vec<u8>, fs::Metadata)> {
    read_regular_file_within_root(canonical_root, file_path, max_bytes).ok()
}

/// Like [`read_file_safely_within_root`], but never downloads an online-only
/// file, and says why a document cannot be read.
pub(super) fn read_document_within_root(
    canonical_root: &Path,
    file_path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, fs::Metadata), KnowledgeSkipReason> {
    check_indexable_without_reading(file_path, max_bytes)?;
    read_regular_file_within_root(canonical_root, file_path, max_bytes)
}

fn read_regular_file_within_root(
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
        let flags = unix_o_nofollow_flag();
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

pub(super) fn load_scoped_ignore_rules(
    canonical_root: &Path,
    dir: &Path,
    rel_dir: &str,
    inherited: &Rc<Vec<IgnoreRule>>,
) -> Rc<Vec<IgnoreRule>> {
    let mut loaded: Option<Vec<IgnoreRule>> = None;
    for ignore_name in [".gitignore", ".shaleignore"] {
        let ignore_path = dir.join(ignore_name);
        let Some((bytes, _)) =
            read_file_safely_within_root(canonical_root, &ignore_path, MAX_IGNORE_FILE_BYTES)
        else {
            continue;
        };
        let Ok(content) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let rules = loaded.get_or_insert_with(|| inherited.as_ref().clone());
        parse_ignore_rules(rel_dir, content, rules);
    }

    match loaded {
        Some(rules) => Rc::new(rules),
        None => Rc::clone(inherited),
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

pub(super) fn normalize_relative_path(root: &Path, path: &Path) -> Option<String> {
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

pub(super) fn extract_utf8_text(bytes: &[u8]) -> Result<String, KnowledgeSkipReason> {
    // Reject binary payloads via NUL-byte detection before UTF-8 decoding.
    if bytes.contains(&0) {
        return Err(KnowledgeSkipReason::Binary);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| KnowledgeSkipReason::ExtractFailed)?;
    if text.trim().is_empty() {
        Err(KnowledgeSkipReason::Empty)
    } else {
        Ok(text.to_owned())
    }
}
