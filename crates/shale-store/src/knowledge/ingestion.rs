//! Safe folder traversal, symlink-protected file reads, scoped ignore rules, and text extraction.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use crate::error::StoreResult;

use super::security::is_sensitive_file_name;
use super::{
    MAX_IGNORE_FILE_BYTES, MAX_IGNORE_RULES, MAX_INDEXABLE_FILES, MAX_WALK_DEPTH, MAX_WALK_DIRS,
    SKIPPED_DIRS, TEXT_EXTENSIONS,
};

// ---------------------------------------------------------------------------
// Directory walker, binary filter, and pure-Rust PDF text-stream extraction
// ---------------------------------------------------------------------------

pub(super) struct DiscoveredFile {
    pub(super) path: PathBuf,
    pub(super) is_pdf: bool,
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

/// Discovers indexable files under `root`, stopping early with a partial list
/// once `is_cancelled` returns `true` (checked once per directory).
pub(super) fn walk_indexable_files(
    root: &Path,
    is_cancelled: &dyn Fn() -> bool,
) -> StoreResult<Vec<DiscoveredFile>> {
    walk_indexable_files_with_limits(root, MAX_WALK_DEPTH, MAX_INDEXABLE_FILES, is_cancelled)
}

pub(super) fn walk_indexable_files_with_limits(
    root: &Path,
    max_depth: usize,
    max_files: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> StoreResult<Vec<DiscoveredFile>> {
    let mut stack: Vec<(PathBuf, usize, Rc<Vec<IgnoreRule>>)> =
        vec![(root.to_path_buf(), 0, Rc::new(Vec::new()))];
    let mut files = Vec::new();
    let mut dirs_visited: usize = 0;

    while let Some((dir, depth, inherited_rules)) = stack.pop() {
        if files.len() >= max_files || dirs_visited >= MAX_WALK_DIRS || is_cancelled() {
            break;
        }
        dirs_visited += 1;

        // Re-verify the directory itself is a real non-symlink directory within root.
        let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            continue;
        }
        let Ok(canonical_dir) = fs::canonicalize(&dir) else {
            continue;
        };
        if !canonical_dir.starts_with(root) || canonical_dir != dir {
            continue;
        }

        let dir_rel = normalize_relative_path(root, &dir).unwrap_or_default();
        let active_rules = load_scoped_ignore_rules(root, &dir, &dir_rel, &inherited_rules);

        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut child_dirs = Vec::new();
        let mut child_files = Vec::new();

        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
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
        for f in child_files {
            if files.len() >= max_files {
                break;
            }
            files.push(f);
        }

        if files.len() >= max_files {
            break;
        }

        child_dirs.sort();
        for d in child_dirs.into_iter().rev() {
            stack.push((d, depth + 1, Rc::clone(&active_rules)));
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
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
pub(super) fn read_file_safely_within_root(
    canonical_root: &Path,
    file_path: &Path,
    max_bytes: u64,
) -> Option<(Vec<u8>, fs::Metadata)> {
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
    let file = opts.open(file_path).ok()?;

    // Verify open file descriptor via fstat to prevent TOCTOU swaps.
    let fd_meta = file.metadata().ok()?;
    if !fd_meta.is_file() || fd_meta.len() == 0 || fd_meta.len() > max_bytes {
        return None;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lstat_meta.dev() != fd_meta.dev() || lstat_meta.ino() != fd_meta.ino() {
            return None;
        }
    }

    let mut bytes = Vec::with_capacity(usize::try_from(fd_meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || (bytes.len() as u64) > max_bytes {
        return None;
    }

    Some((bytes, fd_meta))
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

pub(super) fn extract_utf8_text(bytes: &[u8]) -> Option<String> {
    // Reject binary payloads via NUL-byte detection before UTF-8 decoding.
    if bytes.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}
