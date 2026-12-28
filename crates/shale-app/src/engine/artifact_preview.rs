//! Sandboxed temporary HTML artifact previews opened in the OS default browser.
//!
//! Writes untrusted HTML revisions to a private (`0o700` dir, `0o600` file on Unix;
//! protected owner-only DACL on Windows) session temporary directory wrapped in a
//! strict CSP meta tag and
//! `<meta http-equiv="x-dns-prefetch-control" content="off">`, with
//! `<meta http-equiv="refresh">`, `<meta http-equiv="x-dns-prefetch-control">`,
//! and speculative/external `<link>` tags neutralized (including inside nested
//! `<iframe srcdoc="...">`), inside a static opaque-origin
//! `<iframe sandbox="" referrerpolicy="no-referrer" srcdoc="...">`.
//! Scripts are disabled by default because CSP `default-src 'none'` cannot block
//! script-driven self-navigation. All created files and the session directory are
//! removed on engine shutdown, and orphaned directories from dead PIDs are swept
//! at startup.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use markup5ever::data::{C1_REPLACEMENTS, NAMED_ENTITIES};
use shale_core::{ArtifactKind, ArtifactRevision, MessageId, NotificationLevel};
use shale_mcp::BrowserLauncher;

use super::EngineState;
use super::scheduler::BackgroundTaskKey;

/// Content Security Policy injected into every HTML preview wrapper document.
///
/// Static-safe policy: allows inline styles and `data:` images while blocking
/// scripts, network fetches, external assets, `<base>` hijacking, and form
/// submissions. Note that CSP alone cannot block all browser navigation (such
/// as user-clicked links) or `<link rel="dns-prefetch|preconnect">`; scripts
/// are also disabled via `sandbox=""` and refresh/prefetch tags are neutralized.
pub(super) const HTML_PREVIEW_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';";

/// Content Security Policy used only when the user explicitly opts in to
/// running inline scripts in the preview iframe.
///
/// Still blocks external scripts, network fetches, external images, `<base>`,
/// and form submissions, though browser CSP cannot prevent script-driven frame
/// navigation (`window.location`).
pub(super) const HTML_PREVIEW_CSP_ALLOW_SCRIPTS: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';";

/// Maximum raw HTML artifact size accepted for browser preview (10 MiB).
pub(super) const MAX_HTML_PREVIEW_BYTES: usize = 10 * 1024 * 1024;

/// Maximum preview files retained per engine session before evicting the oldest.
const MAX_PREVIEW_FILES: usize = 32;

/// Maximum characters copied from an artifact's `<title>` into the wrapper document.
const MAX_WRAPPER_TITLE_CHARS: usize = 120;

/// Maximum nested `<iframe srcdoc="...">` depth scanned for unsafe tags.
const MAX_SRCDOC_SANITIZE_DEPTH: usize = 4;

/// Maximum cumulative `<iframe srcdoc="...">` recursive passes across an entire
/// document (across all depths) before failing closed to `data-blocked`.
const MAX_TOTAL_SRCDOC_PASSES: usize = 64;

/// Minimum shared byte budget for decoding and sanitizing nested `srcdoc`
/// payloads across all recursion depths.
const MIN_SRCDOC_INPUT_BUDGET: usize = 64 * 1024;

/// Minimum shared byte budget for cumulative output growth caused by
/// re-escaping nested `srcdoc` payloads across all recursion depths.
const MIN_SRCDOC_OUTPUT_GROWTH_BUDGET: usize = 64 * 1024;

/// Fixed per-invocation overhead charged against the shared `srcdoc` byte budget.
const SRCDOC_CALL_OVERHEAD_BYTES: usize = 64;

/// Minimum unquoted-value run length cached in [`TagScannerCache`] so long
/// overlapping unquoted values scan each byte at most once per depth.
const UNQUOTED_RUN_CACHE_MIN_LEN: usize = 32;

/// Upper bound on the decoded length of any blocked `http-equiv` or `rel` token
/// (longest is `"compression-dictionary/"` = 23 bytes).
const MAX_BLOCKED_ATTR_TOKEN_LEN: usize = 24;

/// Upper bound on WHATWG HTML5 named character reference length (longest entry
/// including trailing `;` is 32 bytes).
const MAX_NAMED_ENTITY_BYTES: usize = 64;

/// Maximum attempts to create a collision-free private temp directory or file.
const MAX_CREATE_ATTEMPTS: usize = 16;

/// Prefix shared by per-process temporary HTML preview directories.
const PREVIEW_DIR_PREFIX: &str = "shale-preview-";

/// Expected hex length of a simple UUID token in a preview directory name.
const PREVIEW_DIR_TOKEN_LEN: usize = 32;

/// Conservative age fallback on non-Unix platforms when process-liveness
/// probing is unavailable or returns an error.
#[cfg(not(unix))]
const ORPHAN_PREVIEW_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

static NEXT_PREVIEW_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct PreviewFilesInner {
    dir: Option<PathBuf>,
    files: VecDeque<PathBuf>,
    closed: bool,
}

/// Tracks temporary HTML preview files created during an engine session so they
/// can be deleted deterministically on shutdown (and on `Drop` as a fallback).
#[derive(Default)]
pub(super) struct ArtifactPreviewFiles {
    inner: Mutex<PreviewFilesInner>,
}

impl ArtifactPreviewFiles {
    /// Returns the session's private preview directory, creating it with owner-only
    /// permissions (`0o700` on Unix, protected owner-only DACL on Windows) on first
    /// use. Returns `None` if cleanup has already started.
    fn ensure_dir(&self) -> std::io::Result<Option<PathBuf>> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return Ok(None);
        }
        if let Some(dir) = &guard.dir {
            return Ok(Some(dir.clone()));
        }
        let dir = create_private_temp_dir()?;
        guard.dir = Some(dir.clone());
        Ok(Some(dir))
    }

    /// Registers a newly created preview file for cleanup, evicting the oldest file
    /// if the per-session cap is exceeded. If shutdown has already begun, deletes
    /// `path` immediately and returns `false`.
    fn register_or_remove(&self, path: &Path) -> bool {
        let (registered, evicted) = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.closed {
                (false, Some(path.to_path_buf()))
            } else {
                guard.files.push_back(path.to_path_buf());
                let evicted = if guard.files.len() > MAX_PREVIEW_FILES {
                    guard.files.pop_front()
                } else {
                    None
                };
                (true, evicted)
            }
        };
        if let Some(stale) = evicted {
            remove_file_best_effort(&stale);
        }
        registered
    }

    /// Removes a specific preview file (for example if launching the browser failed).
    fn remove_tracked(&self, path: &Path) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.files.retain(|entry| entry != path);
        }
        remove_file_best_effort(path);
    }

    /// Marks this tracker closed and deletes all tracked preview files and the
    /// session preview directory. Safe to call multiple times.
    pub(super) fn cleanup(&self) {
        let (files, dir) = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            guard.closed = true;
            (std::mem::take(&mut guard.files), guard.dir.take())
        };
        for file in files {
            remove_file_best_effort(&file);
        }
        if let Some(dir) = dir
            && let Err(err) = fs::remove_dir_all(&dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %err, "failed to remove temporary HTML preview directory");
        }
    }
}

impl Drop for ArtifactPreviewFiles {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn remove_file_best_effort(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(error = %err, "failed to remove temporary HTML preview file");
    }
}

/// Parses `<pid>` from a `shale-preview-<pid>-<32-hex-token>` directory name.
fn parse_preview_dir_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(PREVIEW_DIR_PREFIX)?;
    let (pid_str, token) = rest.split_once('-')?;
    if pid_str.is_empty()
        || !pid_str.bytes().all(|b| b.is_ascii_digit())
        || token.len() != PREVIEW_DIR_TOKEN_LEN
        || !token.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    pid_str.parse::<u32>().ok().filter(|&pid| pid > 0)
}

#[cfg(unix)]
fn current_effective_uid() -> u32 {
    // SAFETY: POSIX libc provides `geteuid(void) -> uid_t` on all Unix targets,
    // `uid_t` matches `std::os::unix::fs::MetadataExt::uid()` (`u32`), and the
    // call takes no pointers, has no preconditions, and never fails.
    unsafe extern "C" {
        safe fn geteuid() -> u32;
    }
    geteuid()
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    // SAFETY: POSIX libc provides `kill(pid_t, int) -> int` on all Unix targets.
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(raw_pid) = i32::try_from(pid) else {
        return true;
    };
    if raw_pid <= 0 {
        return true;
    }
    // SAFETY: `raw_pid` is strictly positive, so POSIX `kill(raw_pid, 0)` probes
    // whether that process exists without delivering a signal.
    if unsafe { kill(raw_pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

#[cfg(unix)]
fn should_keep_unix_preview_dir(pid: u32, meta: &fs::Metadata, current_uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    // Never touch directories owned by another local user in a shared `/tmp`.
    meta.uid() != current_uid || is_pid_alive(pid)
}

#[cfg(windows)]
fn probe_windows_pid_alive(pid: u32) -> Option<bool> {
    use std::ffi::c_void;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const ERROR_ACCESS_DENIED: i32 = 5;

    // SAFETY: Standard Win32 kernel32 process-query APIs available on all
    // supported Windows versions.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    if pid == 0 {
        return Some(true);
    }
    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is read-only
    // and returns NULL on failure or an owned handle closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(ERROR_INVALID_PARAMETER) => Some(false),
            Some(ERROR_ACCESS_DENIED) => Some(true),
            _ => None,
        };
    }
    let mut exit_code: u32 = 0;
    // SAFETY: `handle` is non-null from `OpenProcess` and `exit_code` points to
    // valid writable stack storage that outlives the call.
    let ok = unsafe { GetExitCodeProcess(handle, &raw mut exit_code) };
    // SAFETY: `handle` is owned by this function and closed exactly once.
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    Some(exit_code == STILL_ACTIVE)
}

#[cfg(not(unix))]
fn is_preview_dir_younger_than_orphan_threshold(meta: &fs::Metadata) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| mtime.elapsed().ok())
        .is_none_or(|age| age < ORPHAN_PREVIEW_MIN_AGE)
}

/// Removes orphaned `shale-preview-<pid>-<token>` directories inside `base_dir`
/// whose owning PID is not `current_pid` and for which `should_keep` returns `false`.
///
/// Strictly validates the directory name format and verifies via
/// `symlink_metadata` that the entry is a real directory (not a symlink or file)
/// before calling `remove_dir_all`.
fn sweep_orphaned_preview_dirs_in(
    base_dir: &Path,
    current_pid: u32,
    should_keep: impl Fn(u32, &fs::Metadata) -> bool,
) -> usize {
    let entries = match fs::read_dir(base_dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!(error = %err, "could not read temp directory to sweep HTML previews");
            return 0;
        }
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid) = parse_preview_dir_pid(name_str) else {
            continue;
        };
        if pid == current_pid {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if should_keep(pid, &meta) {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => removed += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(error = %err, "failed to remove orphaned HTML preview directory");
            }
        }
    }
    removed
}

/// Sweeps orphaned `shale-preview-<pid>-*` directories in `std::env::temp_dir()`.
///
/// On Unix, directories must be owned by the current effective UID and process
/// liveness is checked via `kill(pid, 0)`. On Windows, process liveness is
/// probed via `OpenProcess` + `GetExitCodeProcess`, falling back to
/// `ORPHAN_PREVIEW_MIN_AGE` only if probing fails. On other platforms,
/// directories belonging to another PID are removed once older than
/// `ORPHAN_PREVIEW_MIN_AGE`.
pub(super) fn sweep_orphaned_preview_dirs() {
    let base_dir = std::env::temp_dir();
    let current_pid = std::process::id();
    #[cfg(unix)]
    let removed = {
        let current_uid = current_effective_uid();
        sweep_orphaned_preview_dirs_in(&base_dir, current_pid, |pid, meta| {
            should_keep_unix_preview_dir(pid, meta, current_uid)
        })
    };
    #[cfg(windows)]
    let removed = sweep_orphaned_preview_dirs_in(&base_dir, current_pid, |pid, meta| {
        probe_windows_pid_alive(pid)
            .unwrap_or_else(|| is_preview_dir_younger_than_orphan_threshold(meta))
    });
    #[cfg(not(any(unix, windows)))]
    let removed = sweep_orphaned_preview_dirs_in(&base_dir, current_pid, |_pid, meta| {
        is_preview_dir_younger_than_orphan_threshold(meta)
    });
    if removed > 0 {
        tracing::info!(removed, "swept orphaned temporary HTML preview directories");
    }
}

fn create_private_temp_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    create_private_temp_dir_in(&base)
}

fn create_private_temp_dir_in(base: &Path) -> std::io::Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..MAX_CREATE_ATTEMPTS {
        let token = MessageId::new().as_uuid().simple();
        let candidate = base.join(format!("{PREVIEW_DIR_PREFIX}{pid}-{token}"));
        #[cfg(windows)]
        let created = shale_store::windows_acl::create_private_dir(&candidate);
        #[cfg(not(windows))]
        let created = {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(&candidate)
        };
        match created {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
                }
                return Ok(candidate);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary preview directory",
    ))
}

fn write_private_preview_file(dir: &Path, contents: &[u8]) -> std::io::Result<PathBuf> {
    for _ in 0..MAX_CREATE_ATTEMPTS {
        let seq = NEXT_PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
        let token = MessageId::new().as_uuid().simple();
        let candidate = dir.join(format!("preview-{seq}-{token}.html"));
        #[cfg(windows)]
        let opened = shale_store::windows_acl::create_new_private_file(&candidate, false);
        #[cfg(not(windows))]
        let opened = {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            options.open(&candidate)
        };
        let mut file = match opened {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let write_result = (|| -> std::io::Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(contents)?;
            file.flush()
        })();
        drop(file);
        if let Err(err) = write_result {
            remove_file_best_effort(&candidate);
            return Err(err);
        }
        return Ok(candidate);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary preview file",
    ))
}

/// Wraps untrusted artifact HTML inside a host document that enforces a strict
/// CSP meta tag and `<meta http-equiv="x-dns-prefetch-control" content="off">`,
/// neutralizes `<meta http-equiv="refresh">`,
/// `<meta http-equiv="x-dns-prefetch-control">`, and speculative/external
/// `<link>` tags (including inside nested `<iframe srcdoc="...">`), and embeds
/// the payload inside an opaque-origin
/// `<iframe referrerpolicy="no-referrer" srcdoc="...">`.
///
/// When `allow_scripts` is `false` (the safe default), uses [`HTML_PREVIEW_CSP`]
/// and `sandbox=""` (static preview). When `allow_scripts` is `true` (explicit
/// user opt-in), uses [`HTML_PREVIEW_CSP_ALLOW_SCRIPTS`] and
/// `sandbox="allow-scripts"`.
#[must_use]
pub(super) fn wrap_html_preview(
    raw_html: &str,
    fallback_title: &str,
    allow_scripts: bool,
) -> String {
    let raw_title = extract_html_title(raw_html).unwrap_or_else(|| fallback_title.to_owned());
    let escaped_title = escape_html_attr(&truncate_clean_title(&raw_title));
    let sanitized_html = sanitize_preview_html(raw_html);
    let escaped_srcdoc = escape_html_attr(&sanitized_html);
    let (csp, sandbox) = if allow_scripts {
        (HTML_PREVIEW_CSP_ALLOW_SCRIPTS, "allow-scripts")
    } else {
        (HTML_PREVIEW_CSP, "")
    };
    format!(
        "<!DOCTYPE html>\n\
<html>\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"{csp}\">\n\
<meta name=\"referrer\" content=\"no-referrer\">\n\
<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">\n\
<title>{escaped_title}</title>\n\
<style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;background:#fff;}}iframe{{border:0;width:100%;height:100%;display:block;}}</style>\n\
</head>\n\
<body>\n\
<iframe sandbox=\"{sandbox}\" referrerpolicy=\"no-referrer\" title=\"{escaped_title}\" srcdoc=\"{escaped_srcdoc}\"></iframe>\n\
</body>\n\
</html>\n"
    )
}

fn is_html_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r')
}

struct ParsedAttr<'a> {
    name_start: usize,
    name_end: usize,
    inner_start: usize,
    inner_end: usize,
    inner_value: &'a str,
    quote: Option<u8>,
    has_value: bool,
    terminated_by_gt: bool,
}

enum AttrStep<'a> {
    TagEnd {
        end: usize,
    },
    Attr {
        attr: ParsedAttr<'a>,
        next_pos: usize,
        first_gt_in_quotes: Option<usize>,
        closed_at_gt: bool,
    },
}

struct UnquotedRunInfo {
    run_start: usize,
    rel_after_ws_blocked_pos: Option<Option<usize>>,
}

/// Finds the terminating byte index (first HTML whitespace, `>`, or EOF) of an
/// unquoted attribute value starting at `pos`, memoizing long contiguous runs
/// so overlapping unquoted values scan each byte at most once per depth.
fn scan_unquoted_value_end(
    bytes: &[u8],
    pos: usize,
    unquoted_runs: &mut BTreeMap<usize, UnquotedRunInfo>,
) -> usize {
    let Some(&b) = bytes.get(pos) else {
        return bytes.len();
    };
    if is_html_whitespace(b) || b == b'>' {
        return pos;
    }
    if let Some((&run_end, info)) = unquoted_runs.range((pos + 1)..).next()
        && info.run_start <= pos
    {
        return run_end;
    }
    let mut end = pos + 1;
    while let Some(&vb) = bytes.get(end) {
        if is_html_whitespace(vb) || vb == b'>' {
            break;
        }
        end += 1;
    }
    if end - pos >= UNQUOTED_RUN_CACHE_MIN_LEN {
        let mut run_start = pos;
        while run_start > 0 {
            let prev = run_start - 1;
            if let Some(&pb) = bytes.get(prev)
                && !is_html_whitespace(pb)
                && pb != b'>'
            {
                run_start = prev;
            } else {
                break;
            }
        }
        unquoted_runs.insert(
            end,
            UnquotedRunInfo {
                run_start,
                rel_after_ws_blocked_pos: None,
            },
        );
    }
    end
}

/// Scans a single HTML start-tag attribute starting from `Before attribute name
/// state` per WHATWG HTML5 §13.2.5.32–40.
///
/// Guarantees strict forward progress (`next_pos > start_i`) on every `Attr`
/// step and only stops on ASCII delimiter bytes (guaranteed UTF-8 boundaries).
fn scan_one_attr<'a>(
    html: &'a str,
    mut i: usize,
    unquoted_runs: &mut BTreeMap<usize, UnquotedRunInfo>,
) -> AttrStep<'a> {
    let bytes = html.as_bytes();
    // WHATWG HTML5 §13.2.5.32 (Before attribute name state) & §13.2.5.40 (Self-closing start tag).
    while let Some(&b) = bytes.get(i) {
        if is_html_whitespace(b) || b == b'/' {
            i += 1;
            continue;
        }
        if b == b'>' {
            return AttrStep::TagEnd { end: i + 1 };
        }
        break;
    }
    if i >= bytes.len() {
        return AttrStep::TagEnd { end: bytes.len() };
    }

    // WHATWG HTML5 §13.2.5.32–33: a leading `=` in Before attribute name state
    // starts an attribute whose name begins with `=`, consuming subsequent
    // non-delimiter characters (including `"` and `'`) into that attribute name.
    let name_start = i;
    if bytes.get(i) == Some(&b'=') {
        i += 1;
    }
    while let Some(&nb) = bytes.get(i) {
        if is_html_whitespace(nb) || matches!(nb, b'=' | b'/' | b'>') {
            break;
        }
        i += 1;
    }
    let name_end = i;

    // WHATWG HTML5 §13.2.5.34 (After attribute name state).
    while bytes.get(i).is_some_and(|&wb| is_html_whitespace(wb)) {
        i += 1;
    }
    if bytes.get(i) != Some(&b'=') {
        return AttrStep::Attr {
            attr: ParsedAttr {
                name_start,
                name_end,
                inner_start: i,
                inner_end: i,
                inner_value: "",
                quote: None,
                has_value: false,
                terminated_by_gt: false,
            },
            next_pos: i,
            first_gt_in_quotes: None,
            closed_at_gt: false,
        };
    }

    i += 1; // skip '=' -> Before attribute value state (§13.2.5.35)
    while bytes.get(i).is_some_and(|&wb| is_html_whitespace(wb)) {
        i += 1;
    }
    match bytes.get(i).copied() {
        Some(quote @ (b'"' | b'\'')) => {
            i += 1;
            let inner_start = i;
            let mut first_gt_in_quotes = None;
            while let Some(&vb) = bytes.get(i) {
                if vb == quote {
                    break;
                }
                if vb == b'>' && first_gt_in_quotes.is_none() {
                    first_gt_in_quotes = Some(i);
                }
                i += 1;
            }
            let inner_end = i;
            if bytes.get(i) == Some(&quote) {
                i += 1;
            }
            AttrStep::Attr {
                attr: ParsedAttr {
                    name_start,
                    name_end,
                    inner_start,
                    inner_end,
                    inner_value: html.get(inner_start..inner_end).unwrap_or(""),
                    quote: Some(quote),
                    has_value: true,
                    terminated_by_gt: false,
                },
                next_pos: i,
                first_gt_in_quotes,
                closed_at_gt: false,
            }
        }
        Some(b'>') => AttrStep::Attr {
            attr: ParsedAttr {
                name_start,
                name_end,
                inner_start: i,
                inner_end: i,
                inner_value: "",
                quote: None,
                has_value: true,
                terminated_by_gt: true,
            },
            next_pos: i + 1,
            first_gt_in_quotes: None,
            closed_at_gt: true,
        },
        Some(_) => {
            let inner_start = i;
            i = scan_unquoted_value_end(bytes, inner_start, unquoted_runs);
            let terminated_by_gt = bytes.get(i) == Some(&b'>');
            AttrStep::Attr {
                attr: ParsedAttr {
                    name_start,
                    name_end,
                    inner_start,
                    inner_end: i,
                    inner_value: html.get(inner_start..i).unwrap_or(""),
                    quote: None,
                    has_value: true,
                    terminated_by_gt,
                },
                next_pos: i,
                first_gt_in_quotes: None,
                closed_at_gt: false,
            }
        }
        None => AttrStep::Attr {
            attr: ParsedAttr {
                name_start,
                name_end,
                inner_start: i,
                inner_end: i,
                inner_value: "",
                quote: None,
                has_value: true,
                terminated_by_gt: false,
            },
            next_pos: i,
            first_gt_in_quotes: None,
            closed_at_gt: false,
        },
    }
}

/// Performs a single-pass decode of numeric and named HTML5 character
/// references using the complete WHATWG HTML5 named entity table and
/// attribute-value legacy rules (§13.2.5.72–80).
fn decode_html_entities_single_pass(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_amp) = bytes
            .get(i..)
            .and_then(|s| s.iter().position(|&b| b == b'&'))
        else {
            if let Some(tail) = input.get(i..) {
                out.push_str(tail);
            }
            break;
        };
        let amp = i + rel_amp;
        if let Some(prefix) = input.get(i..amp) {
            out.push_str(prefix);
        }
        if let Some(((first, second), consumed)) = decode_entity_at(input, amp) {
            out.push(first);
            if let Some(second) = second {
                out.push(second);
            }
            i = amp + consumed;
        } else {
            out.push('&');
            i = amp + 1;
        }
    }
    out
}

fn decode_entity_at(input: &str, amp: usize) -> Option<((char, Option<char>), usize)> {
    let rest = input.get(amp + 1..)?;
    if let Some(after_hash) = rest.strip_prefix('#') {
        let (is_hex, digits_src) = match after_hash.as_bytes().first() {
            Some(b'x' | b'X') => (true, after_hash.get(1..)?),
            _ => (false, after_hash),
        };
        let digit_len = digits_src
            .bytes()
            .take_while(|&b| {
                if is_hex {
                    b.is_ascii_hexdigit()
                } else {
                    b.is_ascii_digit()
                }
            })
            .count();
        if digit_len == 0 {
            return None;
        }
        let digits = digits_src.get(..digit_len)?;
        let radix = if is_hex { 16 } else { 10 };
        let value = u32::from_str_radix(digits, radix).unwrap_or(u32::MAX);
        let ch = if let Some(c1_idx) = value
            .checked_sub(0x80)
            .and_then(|offset| usize::try_from(offset).ok())
            && let Some(Some(replacement)) = C1_REPLACEMENTS.get(c1_idx)
        {
            *replacement
        } else if value == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(value).unwrap_or('\u{FFFD}')
        };
        let has_semi = digits_src.as_bytes().get(digit_len) == Some(&b';');
        let prefix_len = if is_hex { 3 } else { 2 }; // "&#x" or "&#"
        return Some(((ch, None), prefix_len + digit_len + usize::from(has_semi)));
    }

    // Maximal-munch lookup against the full WHATWG HTML5 named entity table
    // (`NAMED_ENTITIES` maps proper prefixes to `(0, 0)` and valid entries to
    // non-zero Unicode scalar values).
    let rest_bytes = rest.as_bytes();
    let max_len = rest_bytes.len().min(MAX_NAMED_ENTITY_BYTES);
    let mut best_match: Option<(usize, u32, u32)> = None;
    for len in 1..=max_len {
        let b = *rest_bytes.get(len - 1)?;
        if !b.is_ascii() {
            break;
        }
        let prefix = rest.get(..len)?;
        let Some(&(first, second)) = NAMED_ENTITIES.get(prefix) else {
            break;
        };
        if first != 0 {
            best_match = Some((len, first, second));
            if b == b';' {
                break;
            }
        }
    }
    let (matched_len, first, second) = best_match?;
    let ended_with_semi = rest_bytes.get(matched_len - 1) == Some(&b';');
    if !ended_with_semi {
        // WHATWG HTML5 §13.2.5.73: legacy semicolon-less named references in
        // attribute values are not decoded if followed by `=` or ASCII alphanumeric.
        let blocked_in_attr = rest_bytes
            .get(matched_len)
            .is_some_and(|&b| b == b'=' || b.is_ascii_alphanumeric());
        if blocked_in_attr {
            return None;
        }
    }
    let first_ch = char::from_u32(first)?;
    let second_ch = char::from_u32(second).filter(|&ch| ch != '\0');
    Some(((first_ch, second_ch), 1 + matched_len))
}

fn decode_next_char(slice: &str, offset: usize) -> (char, Option<char>, usize) {
    if slice.as_bytes().get(offset) == Some(&b'&')
        && let Some(((first, second), consumed)) = decode_entity_at(slice, offset)
    {
        return (first, second, consumed);
    }
    match slice.get(offset..).and_then(|s| s.chars().next()) {
        Some(ch) => (ch, None, ch.len_utf8()),
        None => ('\0', None, 1),
    }
}

fn attr_name<'a>(html: &'a str, attr: &ParsedAttr<'_>) -> &'a str {
    html.get(attr.name_start..attr.name_end).unwrap_or("")
}

fn is_meta_neutralizable_attr_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("http-equiv") || name.eq_ignore_ascii_case("content")
}

fn is_dangerous_meta_attr(html: &str, attr: &ParsedAttr<'_>) -> bool {
    if !attr_name(html, attr).eq_ignore_ascii_case("http-equiv") {
        return false;
    }
    let slice = attr.inner_value;
    let bytes = slice.as_bytes();
    let mut offset = 0;
    let mut token = String::new();
    let mut saw_trailing_ws = false;
    while offset < bytes.len() {
        let (first, second, consumed) = decode_next_char(slice, offset);
        for ch in [Some(first), second].into_iter().flatten() {
            if ch.is_ascii() && is_html_whitespace(ch as u8) {
                if !token.is_empty() {
                    saw_trailing_ws = true;
                }
            } else {
                if saw_trailing_ws
                    || token.len() >= MAX_BLOCKED_ATTR_TOKEN_LEN
                    || !(ch.is_ascii_alphabetic() || matches!(ch, '-' | '/'))
                {
                    return false;
                }
                token.push(ch);
            }
        }
        offset += consumed;
    }
    let matches_blocked = |value: &str| {
        value.eq_ignore_ascii_case("refresh")
            || value.eq_ignore_ascii_case("x-dns-prefetch-control")
            || value.eq_ignore_ascii_case("link")
    };
    if matches_blocked(&token) {
        return true;
    }
    // Defensively catch unquoted `http-equiv=refresh/>`.
    attr.quote.is_none()
        && attr.terminated_by_gt
        && token.strip_suffix('/').is_some_and(matches_blocked)
}

fn is_link_neutralizable_attr_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("rel")
        || name.eq_ignore_ascii_case("href")
        || name.eq_ignore_ascii_case("imagesrcset")
}

fn is_blocked_link_rel_token(token: &str) -> bool {
    token.eq_ignore_ascii_case("dns-prefetch")
        || token.eq_ignore_ascii_case("preconnect")
        || token.eq_ignore_ascii_case("prefetch")
        || token.eq_ignore_ascii_case("prerender")
        || token.eq_ignore_ascii_case("preload")
        || token.eq_ignore_ascii_case("modulepreload")
        || token.eq_ignore_ascii_case("subresource")
        || token.eq_ignore_ascii_case("compression-dictionary")
        || token.eq_ignore_ascii_case("manifest")
        || token.eq_ignore_ascii_case("pingback")
        || token.eq_ignore_ascii_case("next")
        || token.eq_ignore_ascii_case("prev")
}

fn first_unquoted_rel_token_is_blocked(slice: &str, terminated_by_gt: bool) -> bool {
    let bytes = slice.as_bytes();
    let mut offset = 0;
    let mut token = String::new();
    let mut hit_ws = false;
    while offset < bytes.len() {
        let (first, second, consumed) = decode_next_char(slice, offset);
        for ch in [Some(first), second].into_iter().flatten() {
            if ch.is_ascii() && is_html_whitespace(ch as u8) {
                hit_ws = true;
                break;
            }
            if token.len() >= MAX_BLOCKED_ATTR_TOKEN_LEN
                || !(ch.is_ascii_alphabetic() || matches!(ch, '-' | '/'))
            {
                return false;
            }
            token.push(ch);
        }
        if hit_ws {
            break;
        }
        offset += consumed;
    }
    if token.is_empty() {
        return false;
    }
    is_blocked_link_rel_token(&token)
        || (!hit_ws
            && terminated_by_gt
            && token
                .strip_suffix('/')
                .is_some_and(is_blocked_link_rel_token))
}

/// Scans a maximal unquoted run `[run_start, run_end)` once to find the largest
/// byte offset of a decoded HTML whitespace entity immediately followed by a
/// blocked `rel` token.
fn find_max_after_ws_blocked_rel_pos(
    html: &str,
    run_start: usize,
    run_end: usize,
    terminated_by_gt: bool,
) -> Option<usize> {
    let slice = html.get(run_start..run_end)?;
    if !slice.contains('&') {
        return None;
    }
    let bytes = slice.as_bytes();
    let mut offset = 0;
    let mut max_ws_pos: Option<usize> = None;
    let mut after_ws_pos: Option<usize> = None;
    let mut token = String::new();
    let mut token_invalid = false;
    let mut trailing_slash_ws_pos: Option<usize> = None;

    while offset < bytes.len() {
        let cur_abs = run_start + offset;
        let (first, second, consumed) = decode_next_char(slice, offset);
        for ch in [Some(first), second].into_iter().flatten() {
            if ch.is_ascii() && is_html_whitespace(ch as u8) {
                if let Some(ws_pos) = after_ws_pos
                    && !token.is_empty()
                {
                    if !token_invalid && is_blocked_link_rel_token(&token) {
                        max_ws_pos = Some(ws_pos);
                    }
                    trailing_slash_ws_pos = if terminated_by_gt
                        && !token_invalid
                        && token
                            .strip_suffix('/')
                            .is_some_and(is_blocked_link_rel_token)
                    {
                        Some(ws_pos)
                    } else {
                        None
                    };
                }
                token.clear();
                token_invalid = false;
                after_ws_pos = Some(cur_abs);
            } else {
                trailing_slash_ws_pos = None;
                if after_ws_pos.is_some() && !token_invalid {
                    if token.len() < MAX_BLOCKED_ATTR_TOKEN_LEN
                        && (ch.is_ascii_alphabetic() || matches!(ch, '-' | '/'))
                    {
                        token.push(ch);
                    } else {
                        token_invalid = true;
                    }
                }
            }
        }
        offset += consumed;
    }

    if let Some(ws_pos) = after_ws_pos
        && !token.is_empty()
    {
        if !token_invalid
            && (is_blocked_link_rel_token(&token)
                || (terminated_by_gt
                    && token
                        .strip_suffix('/')
                        .is_some_and(is_blocked_link_rel_token)))
        {
            max_ws_pos = Some(ws_pos);
        }
    } else if let Some(ws_pos) = trailing_slash_ws_pos {
        max_ws_pos = Some(ws_pos);
    }

    max_ws_pos
}

fn rel_value_contains_blocked_token(slice: &str, allow_trailing_slash_on_last: bool) -> bool {
    let bytes = slice.as_bytes();
    let mut offset = 0;
    let mut token = String::new();
    let mut token_invalid = false;
    let mut last_token_was_slash_blocked = false;

    while offset < bytes.len() {
        let (first, second, consumed) = decode_next_char(slice, offset);
        for ch in [Some(first), second].into_iter().flatten() {
            if ch.is_ascii() && is_html_whitespace(ch as u8) {
                if !token.is_empty() {
                    if !token_invalid && is_blocked_link_rel_token(&token) {
                        return true;
                    }
                    last_token_was_slash_blocked = allow_trailing_slash_on_last
                        && !token_invalid
                        && token
                            .strip_suffix('/')
                            .is_some_and(is_blocked_link_rel_token);
                    token.clear();
                    token_invalid = false;
                }
            } else {
                last_token_was_slash_blocked = false;
                if !token_invalid {
                    if token.len() < MAX_BLOCKED_ATTR_TOKEN_LEN
                        && (ch.is_ascii_alphabetic() || matches!(ch, '-' | '/'))
                    {
                        token.push(ch);
                    } else {
                        token_invalid = true;
                    }
                }
            }
        }
        offset += consumed;
    }
    if !token.is_empty() {
        return !token_invalid
            && (is_blocked_link_rel_token(&token)
                || (allow_trailing_slash_on_last
                    && token
                        .strip_suffix('/')
                        .is_some_and(is_blocked_link_rel_token)));
    }
    last_token_was_slash_blocked
}

fn is_dangerous_href_or_imagesrcset(is_imagesrcset: bool, slice: &str) -> bool {
    const DATA_PREFIX: &[u8; 5] = b"data:";

    let bytes = slice.as_bytes();
    let mut offset = 0;
    let mut prefix_len = 0usize;
    while offset < bytes.len() {
        let (first, second, consumed) = decode_next_char(slice, offset);
        for ch in [Some(first), second].into_iter().flatten() {
            if prefix_len == 0 && ch.is_ascii() && (ch as u8) <= 0x20 {
                continue;
            }
            if is_imagesrcset {
                return true;
            }
            if prefix_len == 0 && ch == '#' {
                return false;
            }
            let Some(&expected) = DATA_PREFIX.get(prefix_len) else {
                return false;
            };
            if !ch.is_ascii() || ch.to_ascii_lowercase() as u8 != expected {
                return true;
            }
            prefix_len += 1;
            if prefix_len == DATA_PREFIX.len() {
                return false;
            }
        }
        offset += consumed;
    }
    prefix_len > 0
}

fn is_dangerous_link_attr(
    html: &str,
    attr: &ParsedAttr<'_>,
    unquoted_runs: &mut BTreeMap<usize, UnquotedRunInfo>,
) -> bool {
    let name = attr_name(html, attr);
    if name.eq_ignore_ascii_case("rel") {
        if attr.quote.is_none() && attr.inner_value.len() >= UNQUOTED_RUN_CACHE_MIN_LEN {
            if first_unquoted_rel_token_is_blocked(attr.inner_value, attr.terminated_by_gt) {
                return true;
            }
            if let Some(info) = unquoted_runs.get_mut(&attr.inner_end) {
                let max_ws_pos = *info.rel_after_ws_blocked_pos.get_or_insert_with(|| {
                    find_max_after_ws_blocked_rel_pos(
                        html,
                        info.run_start,
                        attr.inner_end,
                        attr.terminated_by_gt,
                    )
                });
                return max_ws_pos.is_some_and(|ws_pos| ws_pos >= attr.inner_start);
            }
        }
        return rel_value_contains_blocked_token(
            attr.inner_value,
            attr.quote.is_none() && attr.terminated_by_gt,
        );
    }
    if name.eq_ignore_ascii_case("href") || name.eq_ignore_ascii_case("imagesrcset") {
        return is_dangerous_href_or_imagesrcset(
            name.eq_ignore_ascii_case("imagesrcset"),
            attr.inner_value,
        );
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpanEdit {
    start: usize,
    end: usize,
    replacement: String,
}

struct SrcdocRewriteEdit {
    name_start: usize,
    name_end: usize,
    inner_start: usize,
    inner_end: usize,
    replacement: String,
}

#[derive(Default)]
struct PendingEdits {
    /// High-priority narrow attribute-name renames (`name_start..name_end ->
    /// "data-blocked"`). Never eclipsed by any value scrub or `srcdoc` rewrite.
    attr_names: Vec<(usize, usize)>,
    /// Optional value scrubs for neutralized attributes; skipped if overlapping
    /// any attribute-name rename or surviving `srcdoc` attribute.
    value_scrubs: Vec<SpanEdit>,
    /// Candidate `<iframe srcdoc="...">` inner-value rewrites paired with the
    /// `srcdoc` attribute-name span so overlapping rewrites fail closed to
    /// `name_start..name_end -> "data-blocked"`.
    srcdoc_rewrites: Vec<SrcdocRewriteEdit>,
}

fn overlaps_sorted_disjoint(intervals: &[(usize, usize)], start: usize, end: usize) -> bool {
    if start >= end || intervals.is_empty() {
        return false;
    }
    let idx = intervals.partition_point(|&(_, interval_end)| interval_end <= start);
    intervals
        .get(idx)
        .is_some_and(|&(interval_start, _)| interval_start < end)
}

fn normalize_disjoint_spans(spans: &mut Vec<(usize, usize)>) {
    spans.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut cursor = 0usize;
    spans.retain(|&(start, end)| {
        if start >= end || start < cursor {
            return false;
        }
        cursor = end;
        true
    });
}

impl PendingEdits {
    fn is_empty(&self) -> bool {
        self.attr_names.is_empty()
            && self.value_scrubs.is_empty()
            && self.srcdoc_rewrites.is_empty()
    }

    fn resolve(mut self) -> Vec<SpanEdit> {
        normalize_disjoint_spans(&mut self.attr_names);

        // Resolve `srcdoc` inner-value rewrites against each other and against
        // attribute-name edits. Any `srcdoc` rewrite whose `[name_start,
        // inner_end)` span overlaps an attribute-name edit or another `srcdoc`
        // rewrite fails closed: drop the wide inner-value rewrite and emit only
        // the narrow `name_start..name_end -> "data-blocked"` edit.
        let mut kept_srcdocs: Vec<SrcdocRewriteEdit> = Vec::new();
        if !self.srcdoc_rewrites.is_empty() {
            self.srcdoc_rewrites.sort_by(|a, b| {
                a.name_start
                    .cmp(&b.name_start)
                    .then_with(|| a.inner_end.cmp(&b.inner_end))
            });
            let mut conflicted = vec![false; self.srcdoc_rewrites.len()];
            let mut max_end = 0usize;
            let mut max_end_idx: Option<usize> = None;
            for (idx, rewrite) in self.srcdoc_rewrites.iter().enumerate() {
                if let Some(prev_idx) = max_end_idx
                    && rewrite.name_start < max_end
                {
                    if let Some(slot) = conflicted.get_mut(idx) {
                        *slot = true;
                    }
                    if let Some(slot) = conflicted.get_mut(prev_idx) {
                        *slot = true;
                    }
                }
                if rewrite.inner_end > max_end {
                    max_end = rewrite.inner_end;
                    max_end_idx = Some(idx);
                }
                if !conflicted.get(idx).copied().unwrap_or(false)
                    && overlaps_sorted_disjoint(
                        &self.attr_names,
                        rewrite.name_start,
                        rewrite.inner_end,
                    )
                    && let Some(slot) = conflicted.get_mut(idx)
                {
                    *slot = true;
                }
            }

            let mut added_fallback_names = false;
            for (rewrite, is_conflicted) in self.srcdoc_rewrites.into_iter().zip(conflicted) {
                if is_conflicted {
                    self.attr_names.push((rewrite.name_start, rewrite.name_end));
                    added_fallback_names = true;
                } else {
                    kept_srcdocs.push(rewrite);
                }
            }
            if added_fallback_names {
                normalize_disjoint_spans(&mut self.attr_names);
            }
        }

        // Protect all attribute-name spans and surviving `srcdoc` spans so no
        // `value_scrub` can ever eclipse a `data-blocked` rename or a surviving
        // `srcdoc` rewrite.
        let mut reserved = Vec::with_capacity(self.attr_names.len() + kept_srcdocs.len());
        reserved.extend_from_slice(&self.attr_names);
        for rewrite in &kept_srcdocs {
            reserved.push((rewrite.name_start, rewrite.inner_end));
        }
        normalize_disjoint_spans(&mut reserved);

        let mut resolved = Vec::with_capacity(
            self.attr_names.len() + kept_srcdocs.len() + self.value_scrubs.len(),
        );
        for (start, end) in self.attr_names {
            resolved.push(SpanEdit {
                start,
                end,
                replacement: "data-blocked".to_owned(),
            });
        }
        for rewrite in kept_srcdocs {
            resolved.push(SpanEdit {
                start: rewrite.inner_start,
                end: rewrite.inner_end,
                replacement: rewrite.replacement,
            });
        }

        if !self.value_scrubs.is_empty() {
            self.value_scrubs
                .sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
            let mut last_scrub_end = 0usize;
            for scrub in self.value_scrubs {
                if scrub.start >= scrub.end
                    || scrub.start < last_scrub_end
                    || overlaps_sorted_disjoint(&reserved, scrub.start, scrub.end)
                {
                    continue;
                }
                last_scrub_end = scrub.end;
                resolved.push(scrub);
            }
        }

        resolved.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));
        resolved
    }
}

/// Shared work and amplification budget threaded across all recursive
/// `<iframe srcdoc="...">` sanitization passes for a single root document.
struct SrcdocBudget {
    remaining_passes: usize,
    remaining_input_bytes: usize,
    remaining_output_growth: usize,
}

impl SrcdocBudget {
    fn for_root(root_html_len: usize) -> Self {
        Self {
            remaining_passes: MAX_TOTAL_SRCDOC_PASSES,
            remaining_input_bytes: root_html_len
                .saturating_mul(2)
                .clamp(MIN_SRCDOC_INPUT_BUDGET, MAX_HTML_PREVIEW_BYTES),
            remaining_output_growth: root_html_len
                .clamp(MIN_SRCDOC_OUTPUT_GROWTH_BUDGET, MAX_HTML_PREVIEW_BYTES),
        }
    }

    fn try_consume_pass(&mut self, input_len: usize) -> bool {
        let cost = input_len.saturating_add(SRCDOC_CALL_OVERHEAD_BYTES);
        if self.remaining_passes == 0 || cost > self.remaining_input_bytes {
            return false;
        }
        self.remaining_passes -= 1;
        self.remaining_input_bytes -= cost;
        true
    }

    fn try_consume_output_growth(&mut self, growth: usize) -> bool {
        if growth > self.remaining_output_growth {
            return false;
        }
        self.remaining_output_growth -= growth;
        true
    }
}

/// Replaces every contiguous run of non-delimiter characters with `"x"` while
/// preserving HTML tag/attribute delimiters (`"`, `'`, `=`, `/`, and HTML
/// whitespace). Callers already exclude `<` and `>`, so this preserves HTML5
/// tokenizer state transitions identically while removing payload text and
/// guaranteeing `out.len() <= inner_value.len()`.
fn scrub_value_preserving_delimiters(inner_value: &str) -> String {
    let mut out = String::with_capacity(inner_value.len().min(64));
    let mut in_token = false;
    for ch in inner_value.chars() {
        let is_delim = ch.is_ascii()
            && (is_html_whitespace(ch as u8) || matches!(ch as u8, b'"' | b'\'' | b'=' | b'/'));
        if is_delim {
            out.push(ch);
            in_token = false;
        } else if !in_token {
            out.push('x');
            in_token = true;
        }
    }
    out
}

/// Neutralizes an attribute in place without adding or removing `<`, `>`, `"`,
/// `'`, `=`, or `/`, making tag-splicing or outer-attribute merging impossible.
fn push_attr_neutralize_edits(attr: &ParsedAttr<'_>, edits: &mut PendingEdits) {
    edits.attr_names.push((attr.name_start, attr.name_end));
    if !attr.has_value || attr.inner_start >= attr.inner_end {
        return;
    }
    if attr.inner_value.contains(['<', '>']) {
        return;
    }
    // Preserve `-->` / `--!>` comment closers when an unquoted attribute ends
    // immediately before `>`.
    if attr.quote.is_none()
        && attr.terminated_by_gt
        && (attr.inner_value.ends_with("--") || attr.inner_value.ends_with("--!"))
    {
        return;
    }
    let scrubbed = scrub_value_preserving_delimiters(attr.inner_value);
    if scrubbed != attr.inner_value {
        edits.value_scrubs.push(SpanEdit {
            start: attr.inner_start,
            end: attr.inner_end,
            replacement: scrubbed,
        });
    }
}

fn push_srcdoc_edits(
    attr: &ParsedAttr<'_>,
    depth: usize,
    disallow_srcdoc_rewrite: bool,
    budget: &mut SrcdocBudget,
    edits: &mut PendingEdits,
) {
    if depth >= MAX_SRCDOC_SANITIZE_DEPTH {
        push_attr_neutralize_edits(attr, edits);
        return;
    }
    if !attr.has_value || attr.inner_value.is_empty() {
        return;
    }
    if !budget.try_consume_pass(attr.inner_value.len()) {
        push_attr_neutralize_edits(attr, edits);
        return;
    }
    let decoded = decode_html_entities_single_pass(attr.inner_value);
    let sanitized = sanitize_preview_html_depth(&decoded, depth + 1, budget);
    if sanitized == decoded {
        return;
    }

    // Disallow in-place `srcdoc` rewriting whenever this `<iframe>` lies inside
    // a rewound tag or itself contains a quoted `>` (which triggers a rewind),
    // so a decoy `<iframe` in an outer attribute/RCDATA/comment context can
    // never decode entities across a real subsequent `<meta>`/`<link>` tag.
    if !disallow_srcdoc_rewrite && let Some(quote) = attr.quote {
        let other_quote = if quote == b'"' { '\'' } else { '"' };
        if !attr.inner_value.contains('>') && !attr.inner_value.contains(other_quote) {
            let escaped_len = escaped_html_attr_len(&sanitized);
            let growth = escaped_len.saturating_sub(attr.inner_value.len());
            if budget.try_consume_output_growth(growth) {
                edits.srcdoc_rewrites.push(SrcdocRewriteEdit {
                    name_start: attr.name_start,
                    name_end: attr.name_end,
                    inner_start: attr.inner_start,
                    inner_end: attr.inner_end,
                    replacement: escape_html_attr(&sanitized),
                });
                return;
            }
        }
    }
    push_attr_neutralize_edits(attr, edits);
}

#[derive(Clone, Copy)]
struct ChainSummary {
    tag_end: usize,
    first_gt_in_quotes: Option<usize>,
    has_dangerous_meta: bool,
    has_dangerous_link: bool,
    first_meta_attr_pos: Option<usize>,
    first_link_attr_pos: Option<usize>,
    first_srcdoc_pos: Option<usize>,
}

struct ChainStepFrame {
    pos: usize,
    first_gt_in_quotes: Option<usize>,
    is_meta_attr: bool,
    is_dangerous_meta: bool,
    is_link_attr: bool,
    is_dangerous_link: bool,
    is_srcdoc: bool,
}

enum ChainLookup {
    Cached(ChainSummary),
    Direct {
        summary: ChainSummary,
        frames: Vec<ChainStepFrame>,
    },
}

impl ChainLookup {
    fn summary(&self) -> ChainSummary {
        match self {
            Self::Cached(summary) | Self::Direct { summary, .. } => *summary,
        }
    }
}

/// Memoizes deterministic `Before attribute name` attribute chains and long
/// unquoted attribute-value runs so repeated unclosed or decoy tags never cause
/// quadratic re-scanning.
struct TagScannerCache {
    summaries: HashMap<usize, ChainSummary>,
    unquoted_runs: BTreeMap<usize, UnquotedRunInfo>,
    neutralized_meta_attrs: HashSet<usize>,
    neutralized_link_attrs: HashSet<usize>,
    processed_srcdocs: HashSet<usize>,
}

impl TagScannerCache {
    fn new() -> Self {
        Self {
            summaries: HashMap::new(),
            unquoted_runs: BTreeMap::new(),
            neutralized_meta_attrs: HashSet::new(),
            neutralized_link_attrs: HashSet::new(),
            processed_srcdocs: HashSet::new(),
        }
    }

    fn scan_chain(&mut self, html: &str, start_pos: usize) -> ChainLookup {
        if let Some(&cached) = self.summaries.get(&start_pos) {
            return ChainLookup::Cached(cached);
        }
        let mut cur = start_pos;
        let mut frames = Vec::new();
        let mut has_quoted_gt = false;
        let tail = loop {
            if let Some(&cached) = self.summaries.get(&cur) {
                break cached;
            }
            match scan_one_attr(html, cur, &mut self.unquoted_runs) {
                AttrStep::TagEnd { end } => {
                    break ChainSummary {
                        tag_end: end,
                        first_gt_in_quotes: None,
                        has_dangerous_meta: false,
                        has_dangerous_link: false,
                        first_meta_attr_pos: None,
                        first_link_attr_pos: None,
                        first_srcdoc_pos: None,
                    };
                }
                AttrStep::Attr {
                    attr,
                    next_pos,
                    first_gt_in_quotes,
                    closed_at_gt,
                } => {
                    if first_gt_in_quotes.is_some() {
                        has_quoted_gt = true;
                    }
                    let name = attr_name(html, &attr);
                    let is_meta_attr = is_meta_neutralizable_attr_name(name);
                    let is_dangerous_meta = is_meta_attr && is_dangerous_meta_attr(html, &attr);
                    let is_link_attr = is_link_neutralizable_attr_name(name);
                    let is_dangerous_link = is_link_attr
                        && is_dangerous_link_attr(html, &attr, &mut self.unquoted_runs);
                    let is_srcdoc = name.eq_ignore_ascii_case("srcdoc");
                    frames.push(ChainStepFrame {
                        pos: cur,
                        first_gt_in_quotes,
                        is_meta_attr,
                        is_dangerous_meta,
                        is_link_attr,
                        is_dangerous_link,
                        is_srcdoc,
                    });
                    if closed_at_gt {
                        break ChainSummary {
                            tag_end: next_pos,
                            first_gt_in_quotes: None,
                            has_dangerous_meta: false,
                            has_dangerous_link: false,
                            first_meta_attr_pos: None,
                            first_link_attr_pos: None,
                            first_srcdoc_pos: None,
                        };
                    }
                    cur = next_pos;
                }
            }
        };

        let store_in_cache = !self.summaries.is_empty() || has_quoted_gt;
        let mut summary = tail;
        for frame in frames.iter().rev() {
            summary = ChainSummary {
                tag_end: summary.tag_end,
                first_gt_in_quotes: frame.first_gt_in_quotes.or(summary.first_gt_in_quotes),
                has_dangerous_meta: frame.is_dangerous_meta || summary.has_dangerous_meta,
                has_dangerous_link: frame.is_dangerous_link || summary.has_dangerous_link,
                first_meta_attr_pos: if frame.is_meta_attr {
                    Some(frame.pos)
                } else {
                    summary.first_meta_attr_pos
                },
                first_link_attr_pos: if frame.is_link_attr {
                    Some(frame.pos)
                } else {
                    summary.first_link_attr_pos
                },
                first_srcdoc_pos: if frame.is_srcdoc {
                    Some(frame.pos)
                } else {
                    summary.first_srcdoc_pos
                },
            };
            if store_in_cache {
                self.summaries.insert(frame.pos, summary);
            }
        }
        if store_in_cache {
            ChainLookup::Cached(summary)
        } else {
            ChainLookup::Direct { summary, frames }
        }
    }
}

fn visit_cached_chain_attrs(
    html: &str,
    summaries: &HashMap<usize, ChainSummary>,
    unquoted_runs: &mut BTreeMap<usize, UnquotedRunInfo>,
    visited: &mut HashSet<usize>,
    first_pos: Option<usize>,
    next_of: impl Fn(&ChainSummary) -> Option<usize>,
    mut on_attr: impl FnMut(&ParsedAttr<'_>),
) {
    let mut pos = first_pos;
    while let Some(attr_pos) = pos {
        if !visited.insert(attr_pos) {
            break;
        }
        match scan_one_attr(html, attr_pos, unquoted_runs) {
            AttrStep::Attr {
                attr,
                next_pos,
                closed_at_gt,
                ..
            } => {
                on_attr(&attr);
                pos = if closed_at_gt {
                    None
                } else {
                    summaries.get(&next_pos).and_then(&next_of)
                };
            }
            AttrStep::TagEnd { .. } => break,
        }
    }
}

fn visit_direct_chain_attrs(
    html: &str,
    frames: &[ChainStepFrame],
    unquoted_runs: &mut BTreeMap<usize, UnquotedRunInfo>,
    visited: &mut HashSet<usize>,
    predicate: impl Fn(&ChainStepFrame) -> bool,
    mut on_attr: impl FnMut(&ParsedAttr<'_>),
) {
    for frame in frames {
        if !predicate(frame) || !visited.insert(frame.pos) {
            continue;
        }
        if let AttrStep::Attr { attr, .. } = scan_one_attr(html, frame.pos, unquoted_runs) {
            on_attr(&attr);
        }
    }
}

/// Neutralizes `<meta http-equiv="refresh">`,
/// `<meta http-equiv="x-dns-prefetch-control">`, speculative/external `<link>`
/// tags, and nested `<iframe srcdoc="...">` payloads up to
/// [`MAX_SRCDOC_SANITIZE_DEPTH`] with bounded linear total work across all
/// recursion depths.
///
/// Intentionally does not skip `<!-- ... -->` comment spans or RCDATA/RAWTEXT
/// elements (`<title>`, `<textarea>`, `<style>`, `<script>`) so parser context
/// differentials cannot mask real tags, and performs structure-preserving
/// attribute neutralization so decoy tags cannot erase, eclipse, or merge outer
/// tag boundaries.
fn sanitize_preview_html(html: &str) -> String {
    let mut budget = SrcdocBudget::for_root(html.len());
    sanitize_preview_html_depth(html, 0, &mut budget)
}

fn sanitize_preview_html_depth(html: &str, depth: usize, budget: &mut SrcdocBudget) -> String {
    let bytes = html.as_bytes();
    let mut cache = TagScannerCache::new();
    let mut edits = PendingEdits::default();
    let mut rewound_until = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_lt) = bytes
            .get(i..)
            .and_then(|s| s.iter().position(|&b| b == b'<'))
        else {
            break;
        };
        let lt = i + rel_lt;
        let first_after = bytes.get(lt + 1).copied().map(|b| b.to_ascii_lowercase());
        if matches!(first_after, Some(b'm' | b'l' | b'i')) {
            let mut name_end = lt + 1;
            while bytes
                .get(name_end)
                .is_some_and(|&b| b.is_ascii_alphanumeric())
            {
                name_end += 1;
            }
            let valid_delim = bytes
                .get(name_end)
                .is_none_or(|&b| is_html_whitespace(b) || matches!(b, b'/' | b'>'));
            if valid_delim {
                let inside_rewound_tag = lt < rewound_until;
                let tag_name = html.get(lt + 1..name_end).unwrap_or("");
                if tag_name.eq_ignore_ascii_case("meta") {
                    let lookup = cache.scan_chain(html, name_end);
                    let summary = lookup.summary();
                    if summary.has_dangerous_meta {
                        match &lookup {
                            ChainLookup::Cached(_) => visit_cached_chain_attrs(
                                html,
                                &cache.summaries,
                                &mut cache.unquoted_runs,
                                &mut cache.neutralized_meta_attrs,
                                summary.first_meta_attr_pos,
                                |s| s.first_meta_attr_pos,
                                |attr| push_attr_neutralize_edits(attr, &mut edits),
                            ),
                            ChainLookup::Direct { frames, .. } => visit_direct_chain_attrs(
                                html,
                                frames,
                                &mut cache.unquoted_runs,
                                &mut cache.neutralized_meta_attrs,
                                |f| f.is_meta_attr,
                                |attr| push_attr_neutralize_edits(attr, &mut edits),
                            ),
                        }
                    }
                    if summary.first_gt_in_quotes.is_some() {
                        rewound_until = rewound_until.max(summary.tag_end);
                        i = name_end;
                    } else {
                        i = summary.tag_end;
                    }
                    continue;
                }
                if tag_name.eq_ignore_ascii_case("link") {
                    let lookup = cache.scan_chain(html, name_end);
                    let summary = lookup.summary();
                    if summary.has_dangerous_link {
                        match &lookup {
                            ChainLookup::Cached(_) => visit_cached_chain_attrs(
                                html,
                                &cache.summaries,
                                &mut cache.unquoted_runs,
                                &mut cache.neutralized_link_attrs,
                                summary.first_link_attr_pos,
                                |s| s.first_link_attr_pos,
                                |attr| push_attr_neutralize_edits(attr, &mut edits),
                            ),
                            ChainLookup::Direct { frames, .. } => visit_direct_chain_attrs(
                                html,
                                frames,
                                &mut cache.unquoted_runs,
                                &mut cache.neutralized_link_attrs,
                                |f| f.is_link_attr,
                                |attr| push_attr_neutralize_edits(attr, &mut edits),
                            ),
                        }
                    }
                    if summary.first_gt_in_quotes.is_some() {
                        rewound_until = rewound_until.max(summary.tag_end);
                        i = name_end;
                    } else {
                        i = summary.tag_end;
                    }
                    continue;
                }
                if tag_name.eq_ignore_ascii_case("iframe") {
                    let lookup = cache.scan_chain(html, name_end);
                    let summary = lookup.summary();
                    let disallow_srcdoc_rewrite =
                        inside_rewound_tag || summary.first_gt_in_quotes.is_some();
                    if summary.first_srcdoc_pos.is_some() {
                        match &lookup {
                            ChainLookup::Cached(_) => visit_cached_chain_attrs(
                                html,
                                &cache.summaries,
                                &mut cache.unquoted_runs,
                                &mut cache.processed_srcdocs,
                                summary.first_srcdoc_pos,
                                |s| s.first_srcdoc_pos,
                                |attr| {
                                    push_srcdoc_edits(
                                        attr,
                                        depth,
                                        disallow_srcdoc_rewrite,
                                        budget,
                                        &mut edits,
                                    );
                                },
                            ),
                            ChainLookup::Direct { frames, .. } => visit_direct_chain_attrs(
                                html,
                                frames,
                                &mut cache.unquoted_runs,
                                &mut cache.processed_srcdocs,
                                |f| f.is_srcdoc,
                                |attr| {
                                    push_srcdoc_edits(
                                        attr,
                                        depth,
                                        disallow_srcdoc_rewrite,
                                        budget,
                                        &mut edits,
                                    );
                                },
                            ),
                        }
                    }
                    if summary.first_gt_in_quotes.is_some() {
                        rewound_until = rewound_until.max(summary.tag_end);
                        i = name_end;
                    } else {
                        i = summary.tag_end;
                    }
                    continue;
                }
            }
        }
        i = lt + 1;
    }

    if edits.is_empty() {
        return html.to_owned();
    }
    let resolved = edits.resolve();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    for edit in resolved {
        if edit.start < cursor {
            continue;
        }
        if let Some(prefix) = html.get(cursor..edit.start) {
            out.push_str(prefix);
        }
        out.push_str(&edit.replacement);
        cursor = edit.end;
    }
    if let Some(tail) = html.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn escaped_html_attr_len(input: &str) -> usize {
    input
        .bytes()
        .map(|b| match b {
            b'&' | b'\'' => 5,
            b'<' | b'>' => 4,
            b'"' => 6,
            _ => 1,
        })
        .sum()
}

fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn truncate_clean_title(input: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "HTML Preview".to_owned();
    }
    trimmed.chars().take(MAX_WRAPPER_TITLE_CHARS).collect()
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open_idx = lower.find("<title")?;
    let after_open = html.get(open_idx + 6..)?;
    let first_after = after_open.chars().next()?;
    if !matches!(first_after, '>' | ' ' | '\t' | '\n' | '\r' | '/') {
        return None;
    }
    let gt = after_open.find('>')?;
    let body = after_open.get(gt + 1..)?;
    let close_idx = body.to_ascii_lowercase().find("</title>")?;
    let inner = body.get(..close_idx)?.trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_owned())
    }
}

fn write_and_open_preview(
    preview_files: &ArtifactPreviewFiles,
    browser_opener: &BrowserLauncher,
    revision: &ArtifactRevision,
    allow_scripts: bool,
) -> std::io::Result<PathBuf> {
    if revision.kind != ArtifactKind::Html {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "only HTML artifacts can be opened as browser previews",
        ));
    }
    if revision.content.len() > MAX_HTML_PREVIEW_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "HTML artifact exceeds the 10 MiB browser preview limit",
        ));
    }
    let Some(dir) = preview_files.ensure_dir()? else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "application is shutting down",
        ));
    };
    let wrapped = wrap_html_preview(&revision.content, &revision.title, allow_scripts);
    let path = write_private_preview_file(&dir, wrapped.as_bytes())?;
    if !preview_files.register_or_remove(&path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "application is shutting down",
        ));
    }
    let Some(path_str) = path.to_str() else {
        preview_files.remove_tracked(&path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "temporary preview path is not valid UTF-8",
        ));
    };
    if let Err(err) = browser_opener(path_str) {
        preview_files.remove_tracked(&path);
        return Err(err);
    }
    Ok(path)
}

/// Dispatches `AppCommand::PreviewArtifact` on a background blocking thread so the
/// UI thread and command loop never perform temp-file or process I/O.
pub(super) fn dispatch_preview_artifact(
    state: &Arc<EngineState>,
    revision: ArtifactRevision,
    allow_scripts: bool,
) {
    let s = Arc::clone(state);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(
        &(
            revision.message_id,
            revision.block_index,
            revision.version,
            &revision.content,
            allow_scripts,
        ),
        &mut hasher,
    );
    let task_key = BackgroundTaskKey::PreviewArtifact(std::hash::Hasher::finish(&hasher));
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let preview_files = Arc::clone(&s.preview_files);
        let opener = s.config.browser_opener.launcher();
        let title = revision.title.clone();
        let res = tokio::task::spawn_blocking(move || {
            write_and_open_preview(&preview_files, &opener, &revision, allow_scripts)
        })
        .await;
        match res {
            Ok(Ok(_path)) => {
                let message = if allow_scripts {
                    format!(
                        "Opened sandboxed preview of {title} in your browser (scripts enabled)."
                    )
                } else {
                    format!("Opened static sandboxed preview of {title} in your browser.")
                };
                s.notify(NotificationLevel::Info, "Opened HTML Preview", message);
            }
            Ok(Err(err)) if err.kind() == std::io::ErrorKind::Interrupted => {
                tracing::debug!("skipped HTML preview launch during shutdown");
            }
            Ok(Err(err)) => {
                s.notify(
                    NotificationLevel::Error,
                    "HTML Preview Failed",
                    format!("Could not open HTML preview: {err}"),
                );
            }
            Err(err) => {
                s.notify(
                    NotificationLevel::Error,
                    "HTML Preview Failed",
                    format!("HTML preview task failed: {err}"),
                );
            }
        }
    }) {
        tracing::debug!("deduplicated in-flight PreviewArtifact request");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shale_core::ArtifactKind;

    fn html_revision(content: &str) -> ArtifactRevision {
        ArtifactRevision {
            version: 1,
            message_id: MessageId::new(),
            block_index: 0,
            kind: ArtifactKind::Html,
            language: Some("html".to_owned()),
            filename: Some("demo.html".to_owned()),
            title: "demo.html".to_owned(),
            content: content.to_owned(),
            line_count: content.lines().count(),
            byte_len: content.len(),
            closed: true,
            start: 0,
            end: content.len(),
        }
    }

    #[test]
    fn wrap_html_preview_injects_static_safe_csp_and_sandboxed_srcdoc() {
        let payload = "<!doctype html><html><head><title>Hi \"There\"</title><meta charset=\"utf-8\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"></head><body><h1>Hello</h1><iframe src=\"https://evil.example\"></iframe><script>fetch('https://evil.example')</script></body></html>";
        let wrapped = wrap_html_preview(payload, "fallback.html", false);

        assert!(
            wrapped.contains(&format!(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"{HTML_PREVIEW_CSP}\">"
            )),
            "wrapper must contain strict CSP meta tag: {wrapped}"
        );
        assert!(wrapped.contains("default-src 'none'; style-src 'unsafe-inline'; img-src data:"));
        assert!(!wrapped.contains("script-src"));
        assert!(wrapped.contains("base-uri 'none'"));
        assert!(wrapped.contains("form-action 'none'"));
        assert!(wrapped.contains("<meta name=\"referrer\" content=\"no-referrer\">"));
        assert!(wrapped.contains("<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">"));
        assert!(wrapped.contains("<iframe sandbox=\"\" referrerpolicy=\"no-referrer\""));
        assert!(!wrapped.contains("allow-scripts"));
        assert!(!wrapped.contains("allow-same-origin"));
        assert!(!wrapped.contains("allow-top-navigation"));
        assert!(!wrapped.contains("allow-popups"));
        assert!(!wrapped.contains("allow-forms"));
        // Meta refresh must be neutralized while benign meta tags remain intact.
        assert!(
            !wrapped.to_ascii_lowercase().contains("refresh"),
            "meta refresh must be stripped: {wrapped}"
        );
        assert!(wrapped.contains("&lt;meta charset=&quot;utf-8&quot;&gt;"));
        // Inner payload must be attribute-escaped so `</iframe>` or quotes cannot break out.
        assert!(
            wrapped.contains("&lt;iframe src=&quot;https://evil.example&quot;&gt;&lt;/iframe&gt;")
        );
        assert!(!wrapped.contains("<iframe src=\"https://evil.example\">"));
        assert!(wrapped.contains("<title>Hi &quot;There&quot;</title>"));
    }

    #[test]
    fn wrap_html_preview_opt_in_scripts_enables_allow_scripts_only_when_requested() {
        let payload = "<!doctype html><html><head><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"></head><body><script>console.log(1)</script></body></html>";
        let wrapped = wrap_html_preview(payload, "demo.html", true);

        assert!(wrapped.contains(&format!(
            "<meta http-equiv=\"Content-Security-Policy\" content=\"{HTML_PREVIEW_CSP_ALLOW_SCRIPTS}\">"
        )));
        assert!(wrapped.contains("<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">"));
        assert!(
            wrapped.contains("<iframe sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\"")
        );
        assert!(!wrapped.contains("allow-same-origin"));
        assert!(!wrapped.contains("allow-top-navigation"));
        assert!(!wrapped.contains("allow-popups"));
        assert!(!wrapped.contains("allow-forms"));
        assert!(!wrapped.to_ascii_lowercase().contains("refresh"));
    }

    #[test]
    fn sanitize_preview_html_handles_obfuscations_bypasses_and_nested_srcdoc() {
        let cases = [
            "<META HTTP-EQUIV='REFRESH' CONTENT='0;url=https://evil.example'>",
            "<meta http-equiv = refresh content=0;url=https://evil.example>",
            "<meta/http-equiv=\"refresh\"/content=\"0;url=https://evil.example\">",
            "<meta http-equiv=\"&#114;efresh\" content=\"0;url=https://evil.example\">",
            "<meta http-equiv=\"&#x72;&#x65;fresh\" content=\"0;url=https://evil.example\">",
            "<meta http-equiv=\"&Tab;refresh \" content=\"0;url=https://evil.example\">",
            "<meta title=\">\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<meta http-equiv=\"content-type\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<meta http-equiv=refresh/>",
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"",
            "<noscript><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"></noscript>",
            // Comment-swallowing desync attempts via RCDATA / attributes:
            "<title><!--</title><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<textarea><!--</textarea><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<div title=\"<!--\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            // Unclosed-quote decoy `<meta` / `<iframe` inside outer attribute values:
            "<div data-x=\"<meta title='\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<div data-x=\"<meta title='\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">'",
            "<div data-x=\"<iframe title='\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">'",
            "<div data-x=\"<iframe srcdoc='&lt;meta http-equiv=refresh&gt;' title='\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">'",
            // Nested iframe srcdoc with standard, numeric, and legacy semicolon-less entities:
            "<iframe srcdoc=\"&lt;meta http-equiv=&quot;refresh&quot; content=&quot;0;url=https://evil.example&quot;&gt;\"></iframe>",
            "<iframe srcdoc=\"&#x3c;meta http-equiv=&#x22;refresh&#x22; content=&#x22;0;url=https://evil.example&#x22;&#x3e;\"></iframe>",
            "<iframe srcdoc=\"&lt;meta http-equiv=&quot;refresh&quot content=&quot;0;url=https://evil.example&quot;&gt;\"></iframe>",
        ];
        for case in cases {
            let out = sanitize_preview_html(case);
            assert!(
                !out.to_ascii_lowercase().contains("evil.example")
                    && !out.to_ascii_lowercase().contains("refresh"),
                "expected meta refresh neutralized for {case:?}, got {out:?}"
            );
        }

        // Benign meta tags and comments stay intact.
        let benign = "<!-- layout header -->\
                      <meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">";
        assert_eq!(sanitize_preview_html(benign), benign);

        // Excessively nested iframe srcdoc is emptied defensively.
        let mut deep =
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">".to_owned();
        for _ in 0..=MAX_SRCDOC_SANITIZE_DEPTH {
            deep = format!("<iframe srcdoc=\"{}\"></iframe>", escape_html_attr(&deep));
        }
        let cleaned = sanitize_preview_html(&deep);
        assert!(
            !cleaned.to_ascii_lowercase().contains("evil.example"),
            "deeply nested srcdoc must be neutralized: {cleaned}"
        );

        // Clean iframe srcdoc is preserved verbatim.
        let clean_iframe = "<iframe srcdoc=\"&lt;p&gt;Safe&lt;/p&gt;\"></iframe>";
        assert_eq!(sanitize_preview_html(clean_iframe), clean_iframe);
    }

    #[test]
    fn sanitize_preview_html_handles_leading_equals_attribute_names() {
        // WHATWG HTML5 §13.2.5.32–33: leading `=` starts an attribute name rather
        // than opening a value for an empty attribute name.
        let cases = [
            "<meta =\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<meta =' http-equiv='refresh' content='0;url=https://evil.example'>",
            "<iframe =\" srcdoc=\"&lt;meta http-equiv=refresh content=0;url=https://evil.example&gt;\"></iframe>",
            "<meta ===\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<meta /=\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<link =\" rel=\"dns-prefetch\" href=\"https://evil.example\">",
        ];
        for case in cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("evil.example")
                    && !lower.contains("refresh")
                    && !lower.contains("dns-prefetch"),
                "expected leading-`=` parser differential neutralized for {case:?}, got {out:?}"
            );
        }
    }

    #[test]
    fn sanitize_preview_html_blocks_decoy_iframe_and_mutation_splicing() {
        // Decoy `<iframe x='` with quoted `>` followed by rewritten `srcdoc` must still
        // neutralize intervening `<meta http-equiv="refresh">` (in attribute and RCDATA).
        let decoy_cases = [
            "<div title=\"<iframe x='\"><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">' srcdoc=\"&lt;meta http-equiv=refresh&gt;\">",
            "<title><iframe x='</title><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">' srcdoc=\"&lt;meta http-equiv=refresh&gt;\">",
            "<iframe title=\"a>b\" srcdoc=\"&lt;meta http-equiv=refresh content=0;url=https://evil.example&gt;\"></iframe>",
            "<iframe srcdoc='<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">'></iframe>",
            "<iframe srcdoc='&lt;meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"&gt;'></iframe>",
        ];
        for case in decoy_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("evil.example") && !lower.contains("refresh"),
                "expected decoy iframe and inner refresh neutralized for {case:?}, got {out:?}"
            );
        }

        // Tag-splicing attempts must never reconstruct a live `<meta>` tag.
        let splice_cases = [
            "<me<meta http-equiv=\"refresh\">ta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<meta<meta http-equiv=\"refresh\">http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<<meta http-equiv=\"refresh\">meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
        ];
        for case in splice_cases {
            let out = sanitize_preview_html(case);
            assert!(
                !out.to_ascii_lowercase().contains("<meta http-equiv"),
                "splice attempt must not create a live meta tag for {case:?}, got {out:?}"
            );
        }

        // Structure-preserving neutralization must never erase quotes/closing `>`
        // and merge a benign `<meta>` with a subsequent `<div>`'s attributes.
        let merge_meta = "<meta title=\"><meta http-equiv='refresh' a=b\"><div title=\"x\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">";
        let merged_out = sanitize_preview_html(merge_meta);
        assert!(
            merged_out.contains("a=b\"><div "),
            "outer quote and tag boundary must stay intact: {merged_out:?}"
        );

        let merge_srcdoc = "<meta title=\"><iframe srcdoc='&lt;meta http-equiv=refresh&gt;\"' x=1><div title=\"y\" http-equiv=\"refresh\" content=\"0;url=https://evil.example\">";
        let merged_srcdoc_out = sanitize_preview_html(merge_srcdoc);
        assert!(
            merged_srcdoc_out.contains("' x=1><div "),
            "outer quote parity around srcdoc must stay intact: {merged_srcdoc_out:?}"
        );
    }

    #[test]
    fn sanitize_preview_html_decodes_full_html5_named_entities() {
        let cases = [
            "<iframe srcdoc=\"&lt;meta http-equiv&equals;&quot;refresh&quot; content&equals;&quot;0;url=https://evil.example&quot;&gt;\"></iframe>",
            "<iframe srcdoc=\"&lt;meta&sol;http-equiv=refresh content=0;url=https://evil.example&gt;\"></iframe>",
            "<iframe srcdoc=\"&lt;meta http-equiv=&quot;&amp;&num;114;efresh&quot; content=&quot;0;url=https://evil.example&quot;&gt;\"></iframe>",
            "<iframe srcdoc=\"&lt;meta http-equiv=&quot;&amp;#x72&semi;efresh&quot; content=&quot;0;url=https://evil.example&quot;&gt;\"></iframe>",
            "<iframe srcdoc=\"&lt;link rel&equals;&quot;preconnect&quot; href&equals;&quot;https&colon;&sol;&sol;evil.example&quot;&gt;\"></iframe>",
        ];
        for case in cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("evil.example")
                    && !lower.contains("refresh")
                    && !lower.contains("preconnect"),
                "expected HTML5 named-entity srcdoc neutralized for {case:?}, got {out:?}"
            );
        }

        // Direct checks of HTML5 entity decoding, C1 replacements, two-char entities,
        // and §13.2.5.73 legacy attribute-value rules.
        assert_eq!(
            decode_html_entities_single_pass("&equals;&sol;&num;&semi;&colon;"),
            "=/#;:"
        );
        assert_eq!(decode_html_entities_single_pass("&#128;"), "€");
        assert_eq!(
            decode_html_entities_single_pass("&NotEqualTilde;"),
            "\u{2242}\u{0338}"
        );
        // Legacy semicolon-less entities are blocked in attributes when followed by
        // `=` or ASCII alphanumeric, and decoded otherwise.
        assert_eq!(
            decode_html_entities_single_pass("?a=1&copy=2"),
            "?a=1&copy=2"
        );
        assert_eq!(decode_html_entities_single_pass("&notit;"), "&notit;");
        assert_eq!(decode_html_entities_single_pass("&lt /"), "< /");
    }

    #[test]
    fn sanitize_preview_html_neutralizes_speculative_links_and_dns_prefetch_control() {
        let dangerous = [
            "<link rel=\"dns-prefetch\" href=\"https://secret.evil.example\">",
            "<link rel=\"preconnect\" href=\"https://secret.evil.example\">",
            "<link rel=\"prefetch\" href=\"https://secret.evil.example/a\">",
            "<link rel=\"prerender\" href=\"https://secret.evil.example/a\">",
            "<link rel=\"preload\" href=\"https://secret.evil.example/a\" as=\"fetch\">",
            "<link rel=\"modulepreload\" href=\"https://secret.evil.example/a.js\">",
            "<link rel=\"stylesheet DNS-PREFETCH\" href=\"//secret.evil.example\">",
            "<link rel=\"&#x64;ns-prefetch\" href=\"https://secret.evil.example\">",
            "<link rel=dns-prefetch/>",
            "<link rel=\"preload\" as=\"image\" imagesrcset=\"https://secret.evil.example/a.png 1x\">",
            "<link rel=\"stylesheet\" href=\"https://secret.evil.example/app.css\">",
            "<meta http-equiv=\"x-dns-prefetch-control\" content=\"on\">",
            "<meta http-equiv=\"X-DNS-Prefetch-Control\" content=\"on\">",
            "<iframe srcdoc=\"&lt;link rel=&quot;dns-prefetch&quot; href=&quot;https://secret.evil.example&quot;&gt;\"></iframe>",
            "<iframe srcdoc=\"&lt;meta http-equiv=&quot;x-dns-prefetch-control&quot; content=&quot;on&quot;&gt;\"></iframe>",
        ];
        for case in dangerous {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("secret.evil.example")
                    && !lower.contains("dns-prefetch")
                    && !lower.contains("preconnect")
                    && !lower.contains("prefetch")
                    && !lower.contains("prerender")
                    && !lower.contains("preload")
                    && !lower.contains("x-dns-prefetch-control"),
                "expected speculative link or prefetch meta neutralized for {case:?}, got {out:?}"
            );
        }

        // Benign inline data: icon and fragment links remain intact.
        let benign = "<link rel=\"icon\" href=\"data:image/png;base64,AA==\"><link rel=\"canonical\" href=\"#top\">";
        assert_eq!(sanitize_preview_html(benign), benign);

        // Wrapper static preview injects `x-dns-prefetch-control: off` and strips links.
        let wrapped = wrap_html_preview(
            "<head><link rel=\"dns-prefetch\" href=\"https://secret.evil.example\"><link rel=\"preconnect\" href=\"https://secret.evil.example\"></head><body>ok</body>",
            "demo.html",
            false,
        );
        assert!(wrapped.contains("<meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">"));
        assert!(!wrapped.to_ascii_lowercase().contains("secret.evil.example"));
    }

    #[test]
    fn sanitize_preview_html_runs_in_linear_time_on_pathological_unclosed_tags() {
        let meta_dos = "<meta x=\">x\"".repeat(8_500);
        let iframe_dos = "<iframe x=\">x\"".repeat(7_500);
        let link_dos = "<link x=\">x\"".repeat(8_500);
        let meta_dos_with_tail =
            format!("{meta_dos} http-equiv=\"refresh\" content=\"0;url=https://evil.example\">");
        let iframe_dos_with_tail = format!(
            "{iframe_dos} srcdoc=\"&lt;meta http-equiv=refresh content=0;url=https://evil.example&gt;\">"
        );

        let started = std::time::Instant::now();
        assert_eq!(sanitize_preview_html(&meta_dos), meta_dos);
        assert_eq!(sanitize_preview_html(&iframe_dos), iframe_dos);
        assert_eq!(sanitize_preview_html(&link_dos), link_dos);
        let cleaned_meta = sanitize_preview_html(&meta_dos_with_tail);
        let cleaned_iframe = sanitize_preview_html(&iframe_dos_with_tail);
        let elapsed = started.elapsed();

        assert!(!cleaned_meta.to_ascii_lowercase().contains("evil.example"));
        assert!(!cleaned_iframe.to_ascii_lowercase().contains("evil.example"));
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "pathological 100 KB inputs must finish in linear time, took {elapsed:?}"
        );
    }

    #[test]
    fn sanitize_preview_html_blocks_overlapping_decoy_srcdoc_and_entity_mutation_bypasses() {
        let meta_cases = [
            "<meta a=\"><iframe srcdoc=\" http-equiv=refresh content=0;url=https://evil.example &lt;meta/http-equiv=refresh&gt; z=\"\">",
            "<meta a='><iframe srcdoc=' http-equiv=refresh content=0;url=https://evil.example &lt;meta/http-equiv=refresh&gt; z=''>",
            "<meta a=\"><iframe srcdoc=\" http-equiv=x-dns-prefetch-control content=on &lt;meta/http-equiv=refresh&gt; z=\"\">",
            "<meta a='><iframe srcdoc=' http-equiv=x-dns-prefetch-control content=on &lt;meta/http-equiv=refresh&gt; z=''>",
        ];
        for case in meta_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("http-equiv")
                    && !lower.contains("content=")
                    && !lower.contains("srcdoc")
                    && !lower.contains("refresh")
                    && !lower.contains("x-dns-prefetch-control")
                    && !lower.contains("evil.example"),
                "overlapping decoy srcdoc must not eclipse <meta> neutralization for {case:?}, got {out:?}"
            );
        }

        let link_cases = [
            "<link a=\"><iframe srcdoc=\" rel=dns-prefetch href=https://evil.example &lt;meta/http-equiv=refresh&gt; z=\"\">",
            "<link a='><iframe srcdoc=' rel=dns-prefetch href=https://evil.example &lt;meta/http-equiv=refresh&gt; z=''>",
            "<link a=\"><iframe srcdoc=\" rel=preconnect href=https://evil.example &lt;meta/http-equiv=refresh&gt; z=\"\">",
            "<link a='><iframe srcdoc=' rel=preconnect href=https://evil.example &lt;meta/http-equiv=refresh&gt; z=''>",
        ];
        for case in link_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains(" rel=")
                    && !lower.contains(" href=")
                    && !lower.contains("srcdoc")
                    && !lower.contains("dns-prefetch")
                    && !lower.contains("preconnect")
                    && !lower.contains("evil.example"),
                "overlapping decoy srcdoc must not eclipse <link> neutralization for {case:?}, got {out:?}"
            );
        }

        // Decoy `<iframe srcdoc=` inside an outer `<meta>` or `<link>` must never
        // decode entities into live outer attributes.
        let mutation_cases = [
            "<meta a=\"><iframe srcdoc=\" &lt;meta/http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            "<meta a=\"><iframe srcdoc=\" &lt;meta/http-equiv=refresh&gt; http-equiv&equals;refresh content&equals;0;url=https://evil.example z=\"\">",
            "<meta a=\"><iframe srcdoc=\" &lt;meta/http-equiv=refresh&gt; x&#x20;http-equiv=refresh&#x20;content=0;url=https://evil.example z=\"\">",
            "<link a=\"><iframe srcdoc=\" &lt;meta/http-equiv=refresh&gt; rel&equals;dns-prefetch href&equals;https://evil.example z=\"\">",
        ];
        for case in mutation_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                !lower.contains("http-equiv")
                    && !lower.contains(" rel=")
                    && !lower.contains(" href=")
                    && !lower.contains("srcdoc")
                    && !lower.contains("refresh")
                    && !lower.contains("dns-prefetch")
                    && !lower.contains("evil.example"),
                "decoy srcdoc must not mutate outer tag attributes for {case:?}, got {out:?}"
            );
        }

        // Value scrubbing must preserve `=` so an adjacent real quoted attribute
        // value cannot be unquoted into live `<meta>` attributes.
        let preserve_eq_benign = "<meta a=\"><meta http-equiv=refresh content=\" b=\" foo=bar\">";
        let preserved_benign_out = sanitize_preview_html(preserve_eq_benign);
        assert!(
            preserved_benign_out.contains("data-blocked=\" x=\" foo=bar\""),
            "delimiter-preserving value scrub must keep real `b=\"...\"` quoted: {preserved_benign_out:?}"
        );

        let preserve_eq = "<meta a=\"><meta http-equiv=refresh content=\" b=\" http-equiv=refresh content=0;url=https://evil.example\">";
        let preserved_out = sanitize_preview_html(preserve_eq);
        let preserved_lower = preserved_out.to_ascii_lowercase();
        assert!(
            preserved_out.contains("data-blocked=\" x=\"")
                && !preserved_lower.contains("http-equiv")
                && !preserved_lower.contains("refresh")
                && !preserved_lower.contains("evil.example"),
            "delimiter-preserving value scrub must keep `b=\"...\"` quoted and neutralize nested refresh: {preserved_out:?}"
        );

        // Direct check of `PendingEdits::resolve`: overlapping `srcdoc` rewrites
        // against `attr_names` or each other fail closed to `data-blocked`.
        let mut pending = PendingEdits::default();
        pending.attr_names.push((20, 30));
        pending.srcdoc_rewrites.push(SrcdocRewriteEdit {
            name_start: 10,
            name_end: 16,
            inner_start: 18,
            inner_end: 40,
            replacement: "wide-rewrite".to_owned(),
        });
        pending.srcdoc_rewrites.push(SrcdocRewriteEdit {
            name_start: 50,
            name_end: 56,
            inner_start: 58,
            inner_end: 90,
            replacement: "overlap-a".to_owned(),
        });
        pending.srcdoc_rewrites.push(SrcdocRewriteEdit {
            name_start: 70,
            name_end: 76,
            inner_start: 78,
            inner_end: 100,
            replacement: "overlap-b".to_owned(),
        });
        pending.value_scrubs.push(SpanEdit {
            start: 18,
            end: 40,
            replacement: "wide-scrub".to_owned(),
        });
        let resolved = pending.resolve();
        assert_eq!(
            resolved,
            vec![
                SpanEdit {
                    start: 10,
                    end: 16,
                    replacement: "data-blocked".to_owned(),
                },
                SpanEdit {
                    start: 20,
                    end: 30,
                    replacement: "data-blocked".to_owned(),
                },
                SpanEdit {
                    start: 50,
                    end: 56,
                    replacement: "data-blocked".to_owned(),
                },
                SpanEdit {
                    start: 70,
                    end: 76,
                    replacement: "data-blocked".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn sanitize_preview_html_blocks_non_rewound_decoy_iframe_srcdoc_attribute_synthesis() {
        // Decoy `<iframe` inside non-scanned contexts (`<div title=...>`,
        // `<title>`, `<textarea>`, `<!-- ... -->`) that swallows the real
        // closing `>` in an earlier quoted attribute (`first_gt_in_quotes`)
        // must fail closed to `data-blocked` and never decode entity-encoded
        // attributes into live `<meta>` or `<link>` attributes.
        let quoted_gt_before_srcdoc_cases = [
            // Double-quoted `<div title="...">` -> live `<meta refresh>`, `<meta x-dns-prefetch-control>`,
            // `<link dns-prefetch>`, and `<link preconnect>`:
            "<div title=\"<iframe x='\"><meta a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            "<div title=\"<iframe x='\"><meta a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=x-dns-prefetch-control &#99;ontent=on z=\"\">",
            "<div title=\"<iframe x='\"><link a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#114;el=dns-prefetch &#104;ref=https://evil.example z=\"\">",
            "<div title=\"<iframe x='\"><link a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#114;el=preconnect &#104;ref=https://evil.example z=\"\">",
            // Single-quoted `<div title='...'>` / `srcdoc='...'` for `<meta>` and `<link>`:
            "<div title='<iframe x=\"'><meta a='1\" srcdoc=' &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=''>",
            "<div title='<iframe x=\"'><link a='1\" srcdoc=' &lt;meta&#x20;http-equiv=refresh&gt; &#114;el=preconnect &#104;ref=https://evil.example z=''>",
            // RCDATA `<title>` and `<textarea>`:
            "<title><iframe x=\"</title><meta a=\" srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            "<textarea><iframe x=\"</textarea><meta a=\" srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            "<textarea><iframe x=\"</textarea><link a=\" srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#114;el=dns-prefetch &#104;ref=https://evil.example z=\"\">",
            // HTML comment `<!-- ... -->`:
            "<!-- <iframe x=\" --><meta a=\" srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            // `&equals;` and `&#x20;` entity variants for `<meta>` and `<link>`:
            "<div title=\"<iframe x='\"><meta a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; http-equiv&equals;refresh content&equals;0;url=https://evil.example z=\"\">",
            "<div title=\"<iframe x='\"><link a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; rel&equals;dns-prefetch href&equals;https://evil.example z=\"\">",
            "<div title=\"<iframe x='\"><meta a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; x&#x20;http-equiv=refresh&#x20;content=0;url=https://evil.example z=\"\">",
            "<div title=\"<iframe x='\"><link a=\"1' srcdoc=\" &lt;meta&#x20;http-equiv=refresh&gt; x&#x20;rel=preconnect&#x20;href=https://evil.example z=\"\">",
        ];
        for case in quoted_gt_before_srcdoc_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                out.contains("data-blocked=")
                    && !lower.contains("http-equiv")
                    && !lower.contains("content=")
                    && !lower.contains(" rel=")
                    && !lower.contains(" href=")
                    && !lower.contains("srcdoc")
                    && !lower.contains("refresh")
                    && !lower.contains("x-dns-prefetch-control")
                    && !lower.contains("dns-prefetch")
                    && !lower.contains("preconnect")
                    && !lower.contains("evil.example"),
                "decoy <iframe with quoted `>` must not synthesize live <meta>/<link> attrs for {case:?}, got {out:?}"
            );
        }

        // Direct `>` inside `srcdoc`'s own quoted value must also set
        // `first_gt_in_quotes` / disallow in-place rewriting: entity-encoded
        // attributes on the following `<meta>`/`<link>` remain inert, and
        // live attributes are neutralized after rewinding.
        let direct_gt_inert_cases = [
            "<div title=\"<iframe srcdoc='\"><meta &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z=\"\">",
            "<div title=\"<iframe srcdoc=' &lt;meta&#x20;http-equiv=refresh&gt; \"><meta &#104;ttp-equiv=refresh &#99;ontent=0;url=https://evil.example z='\">",
            "<div title=\"<iframe srcdoc='\"><link &#114;el=dns-prefetch &#104;ref=https://evil.example z=\"\">",
        ];
        for case in direct_gt_inert_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            let (_, after_div) = out
                .split_once("\">")
                .expect("outer <div title=...> boundary must remain intact");
            let after_lower = after_div.to_ascii_lowercase();
            assert!(
                out.contains("data-blocked='")
                    && !lower.contains("srcdoc")
                    && !after_lower.contains("http-equiv")
                    && !after_lower.contains("content=")
                    && !after_lower.contains(" rel=")
                    && !after_lower.contains(" href="),
                "direct `>` inside srcdoc value must not decode subsequent <meta>/<link> entities for {case:?}, got {out:?}"
            );
        }

        let direct_gt_live_cases = [
            "<div title=\"<iframe srcdoc='\"><meta http-equiv=refresh content=0;url=https://evil.example z=\"\">",
            "<div title=\"<iframe srcdoc='\"><link rel=dns-prefetch href=https://evil.example z=\"\">",
        ];
        for case in direct_gt_live_cases {
            let out = sanitize_preview_html(case);
            let lower = out.to_ascii_lowercase();
            assert!(
                out.contains("data-blocked='")
                    && !lower.contains("srcdoc")
                    && !lower.contains("http-equiv")
                    && !lower.contains("content=")
                    && !lower.contains(" rel=")
                    && !lower.contains(" href=")
                    && !lower.contains("refresh")
                    && !lower.contains("dns-prefetch")
                    && !lower.contains("evil.example"),
                "direct `>` inside srcdoc value must still rewind and neutralize live <meta>/<link> for {case:?}, got {out:?}"
            );
        }

        // Clean `srcdoc` attributes (even with literal `>` inside quotes) stay
        // verbatim, and normal `srcdoc` tags without quoted `>` still sanitize
        // in place while preserving safe content.
        let clean_literal_gt = "<iframe srcdoc=\"<p>Safe</p>\"></iframe>";
        assert_eq!(sanitize_preview_html(clean_literal_gt), clean_literal_gt);

        let clean_title_gt = "<iframe title=\"a>b\" srcdoc=\"&lt;p&gt;Safe&lt;/p&gt;\"></iframe>";
        assert_eq!(sanitize_preview_html(clean_title_gt), clean_title_gt);

        let normal_mixed = "<iframe srcdoc=\"&lt;meta http-equiv=&quot;refresh&quot; content=&quot;0;url=https://evil.example&quot;&gt;&lt;p&gt;Keep&lt;/p&gt;\"></iframe>";
        let normal_out = sanitize_preview_html(normal_mixed);
        let normal_lower = normal_out.to_ascii_lowercase();
        assert!(
            normal_out.contains("srcdoc=")
                && normal_out.contains("Keep")
                && !normal_lower.contains("refresh")
                && !normal_lower.contains("evil.example"),
            "normal iframe srcdoc without quoted `>` must still sanitize in place: {normal_out:?}"
        );
    }

    #[test]
    fn sanitize_preview_html_handles_unquoted_slash_runs_in_linear_time() {
        let meta_unquoted = format!("{} x='>'>", "<meta/a=".repeat(32_000));
        let meta_equiv_unquoted = format!("{} x='>'>", "<meta/http-equiv=".repeat(16_000));
        let link_rel_unquoted = format!("{} x='>'>", "<link/rel=".repeat(16_000));
        let link_rel_entity_ws = format!(
            "{}&#x20;dns-prefetch x='>'>",
            "<link/rel=a&#x20;".repeat(8_000)
        );
        let link_href_unquoted = format!("{} x='>'>", "<link/href=".repeat(16_000));

        let started = std::time::Instant::now();
        assert_eq!(sanitize_preview_html(&meta_unquoted), meta_unquoted);
        assert_eq!(
            sanitize_preview_html(&meta_equiv_unquoted),
            meta_equiv_unquoted
        );
        assert_eq!(sanitize_preview_html(&link_rel_unquoted), link_rel_unquoted);
        let cleaned_rel = sanitize_preview_html(&link_rel_entity_ws);
        let cleaned_href = sanitize_preview_html(&link_href_unquoted);
        let elapsed = started.elapsed();

        assert!(
            !cleaned_rel.to_ascii_lowercase().contains("rel="),
            "all overlapping unquoted <link/rel=...> with trailing dns-prefetch must be neutralized"
        );
        assert!(
            !cleaned_href.to_ascii_lowercase().contains("href="),
            "all overlapping unquoted <link/href=...> must be neutralized"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "256 KB unquoted `/` pathological inputs must finish in linear time, took {elapsed:?}"
        );
    }

    #[test]
    fn sanitize_preview_html_caps_recursive_srcdoc_work_and_output_amplification() {
        let make_quintic = |n: usize| {
            format!(
                "{}&amp;amp;#x20;x=&amp;amp;apos;&amp;amp;gt;&amp;amp;apos;&amp;#x20;x=&amp;apos;&amp;gt;&amp;apos;&#x20;x=&apos;&gt;&apos; x='>'>",
                "<iframe/srcdoc=".repeat(n)
            )
        };
        let quintic_60 = make_quintic(60);
        let quintic_200 = make_quintic(200);
        let quintic_with_payload = format!(
            "{}&lt;meta/http-equiv=refresh/content=0;url=https://evil.example&gt;&amp;amp;#x20;x=&amp;amp;apos;&amp;amp;gt;&amp;amp;apos;&amp;#x20;x=&amp;apos;&amp;gt;&amp;apos;&#x20;x=&apos;&gt;&apos; x='>'><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">",
            "<iframe/srcdoc=".repeat(200)
        );

        let started = std::time::Instant::now();
        let out_60 = sanitize_preview_html(&quintic_60);
        let out_200 = sanitize_preview_html(&quintic_200);
        let out_payload = sanitize_preview_html(&quintic_with_payload);
        let elapsed = started.elapsed();

        assert!(
            out_60.contains("data-blocked="),
            "nested unquoted srcdoc (n=60) must neutralize budget/depth-exceeded frames"
        );
        assert!(
            out_200.contains("data-blocked="),
            "nested unquoted srcdoc (n=200) must fail closed once shared budget is exhausted"
        );
        let lower_payload = out_payload.to_ascii_lowercase();
        assert!(
            !lower_payload.contains("srcdoc=")
                && !lower_payload.contains("http-equiv=")
                && !lower_payload.contains("evil.example")
                && !lower_payload.contains("refresh"),
            "budget-capped srcdoc input must neutralize every nested and trailing payload"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "nested unquoted srcdoc pathological inputs must finish well under 500ms, took {elapsed:?}"
        );

        // Output amplification cap: literal `&` inside a modified srcdoc would
        // expand 5x under `escape_html_attr`; exceeding the growth budget must
        // fail closed to `data-blocked` instead of amplifying output size.
        let amp = format!(
            "<iframe srcdoc=\"&lt;meta http-equiv=refresh content=0;url=https://evil.example&gt;{}\"></iframe>",
            "&".repeat(80_000)
        );
        let amp_out = sanitize_preview_html(&amp);
        assert!(
            amp_out.len() <= amp.len(),
            "amplification-capped srcdoc must fail closed instead of growing (in={}, out={})",
            amp.len(),
            amp_out.len()
        );
        let lower_amp = amp_out.to_ascii_lowercase();
        assert!(
            !lower_amp.contains("srcdoc=")
                && !lower_amp.contains("evil.example")
                && !lower_amp.contains("refresh"),
            "amplification-capped srcdoc must neutralize srcdoc and payload"
        );

        // Legitimate nested srcdoc within depth and budget continues to work cleanly.
        let mut benign_nested = "<p>Safe nested preview</p>".to_owned();
        for _ in 0..3 {
            benign_nested = format!(
                "<iframe srcdoc=\"{}\"></iframe>",
                escape_html_attr(&benign_nested)
            );
        }
        assert_eq!(sanitize_preview_html(&benign_nested), benign_nested);

        let mut mixed_nested =
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"><p>Keep me</p>"
                .to_owned();
        for _ in 0..3 {
            mixed_nested = format!(
                "<iframe srcdoc=\"{}\"></iframe>",
                escape_html_attr(&mixed_nested)
            );
        }
        let cleaned_mixed = sanitize_preview_html(&mixed_nested);
        let lower_mixed = cleaned_mixed.to_ascii_lowercase();
        assert!(
            !lower_mixed.contains("evil.example") && !lower_mixed.contains("refresh"),
            "legitimate 3-level nested srcdoc must sanitize dangerous meta tags: {cleaned_mixed}"
        );
        assert!(
            cleaned_mixed.contains("Keep me") && cleaned_mixed.contains("srcdoc="),
            "legitimate 3-level nested srcdoc must preserve safe content and iframe structure: {cleaned_mixed}"
        );
    }

    #[test]
    fn extract_html_title_ignores_title_prefix_tags_and_escapes_control_chars() {
        assert_eq!(extract_html_title("<titlebar>No</titlebar>"), None);
        assert_eq!(
            extract_html_title("<TITLE lang=\"en\">  Demo\nPage </title>"),
            Some("Demo\nPage".to_owned())
        );
        let wrapped = wrap_html_preview("<title>Bad\u{0007}Title</title><p>ok</p>", "fb", false);
        assert!(wrapped.contains("<title>Bad Title</title>"));
    }

    #[test]
    fn write_and_open_preview_uses_private_permissions_and_cleans_up() {
        let tracker = ArtifactPreviewFiles::default();
        let opened: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let captured = Arc::clone(&opened);
        let opener: BrowserLauncher = Arc::new(move |target| {
            *captured.lock().unwrap() = Some(PathBuf::from(target));
            Ok(())
        });
        let rev = html_revision("<html><body><button>Click</button></body></html>");
        let path = write_and_open_preview(&tracker, &opener, &rev, false).expect("preview written");
        assert_eq!(opened.lock().unwrap().as_ref(), Some(&path));
        assert!(path.exists());

        let contents = fs::read_to_string(&path).expect("read written preview");
        assert!(contents.contains(HTML_PREVIEW_CSP));
        assert!(contents.contains("sandbox=\"\""));
        assert!(!contents.contains("allow-scripts"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = fs::metadata(&path).expect("file meta").permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "preview file must be mode 0600");
            let dir_mode = fs::metadata(path.parent().expect("parent"))
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "preview dir must be mode 0700");
        }
        #[cfg(windows)]
        {
            let file_dacl = shale_store::windows_acl::inspect_path_dacl(&path)
                .expect("inspect preview file DACL");
            assert!(file_dacl.is_protected, "{file_dacl:?}");
            assert!(!file_dacl.has_inherited_aces, "{file_dacl:?}");
            assert!(!file_dacl.has_builtin_users_ace, "{file_dacl:?}");
            assert!(!file_dacl.has_everyone_ace, "{file_dacl:?}");
            assert!(!file_dacl.has_authenticated_users_ace, "{file_dacl:?}");
            assert!(!file_dacl.has_unexpected_trustees, "{file_dacl:?}");
            assert!(file_dacl.has_current_user_full_control, "{file_dacl:?}");
            assert!(file_dacl.has_system_full_control, "{file_dacl:?}");

            let dir_dacl =
                shale_store::windows_acl::inspect_path_dacl(path.parent().expect("preview parent"))
                    .expect("inspect preview dir DACL");
            assert!(dir_dacl.is_protected, "{dir_dacl:?}");
            assert!(!dir_dacl.has_inherited_aces, "{dir_dacl:?}");
            assert!(!dir_dacl.has_builtin_users_ace, "{dir_dacl:?}");
            assert!(!dir_dacl.has_everyone_ace, "{dir_dacl:?}");
            assert!(!dir_dacl.has_authenticated_users_ace, "{dir_dacl:?}");
            assert!(!dir_dacl.has_unexpected_trustees, "{dir_dacl:?}");
            assert!(dir_dacl.has_current_user_full_control, "{dir_dacl:?}");
            assert!(dir_dacl.has_system_full_control, "{dir_dacl:?}");
            assert!(dir_dacl.all_aces_inheritable, "{dir_dacl:?}");
        }

        let dir = path.parent().expect("parent").to_path_buf();
        tracker.cleanup();
        assert!(!path.exists(), "cleanup must delete preview file");
        assert!(!dir.exists(), "cleanup must delete preview directory");
    }

    #[cfg(windows)]
    #[test]
    fn windows_preview_temp_dir_and_file_strip_broad_parent_aces() {
        let base = tempfile::tempdir().expect("tempdir");
        let broad_temp = base.path().join("redirected_temp");
        fs::create_dir(&broad_temp).expect("create redirected temp");
        let output = std::process::Command::new("icacls")
            .arg(&broad_temp)
            .arg("/grant")
            .arg("*S-1-5-32-545:(OI)(CI)F")
            .arg("/grant")
            .arg("*S-1-1-0:(OI)(CI)R")
            .output()
            .expect("invoke icacls");
        assert!(
            output.status.success(),
            "icacls failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // Control file inherits broad Users/Everyone ACEs from redirected %TEMP%.
        let control = broad_temp.join("control.html");
        fs::write(&control, b"<html>control</html>").expect("write control");
        let control_dacl =
            shale_store::windows_acl::inspect_path_dacl(&control).expect("inspect control DACL");
        assert!(
            control_dacl.has_builtin_users_ace || control_dacl.has_everyone_ace,
            "control file must inherit broad parent ACEs: {control_dacl:?}"
        );

        let preview_dir =
            create_private_temp_dir_in(&broad_temp).expect("create private preview dir");
        let preview_file =
            write_private_preview_file(&preview_dir, b"<html><body>secret</body></html>")
                .expect("write private preview file");

        for (target, expect_inheritable) in [(&preview_dir, true), (&preview_file, false)] {
            let dacl =
                shale_store::windows_acl::inspect_path_dacl(target).expect("inspect preview DACL");
            assert!(dacl.is_protected, "{}: {dacl:?}", target.display());
            assert!(!dacl.has_inherited_aces, "{}: {dacl:?}", target.display());
            assert!(
                !dacl.has_builtin_users_ace,
                "{}: {dacl:?}",
                target.display()
            );
            assert!(!dacl.has_everyone_ace, "{}: {dacl:?}", target.display());
            assert!(
                !dacl.has_authenticated_users_ace,
                "{}: {dacl:?}",
                target.display()
            );
            assert!(
                !dacl.has_unexpected_trustees,
                "{}: {dacl:?}",
                target.display()
            );
            assert!(
                dacl.has_current_user_full_control,
                "{}: {dacl:?}",
                target.display()
            );
            assert!(
                dacl.has_system_full_control,
                "{}: {dacl:?}",
                target.display()
            );
            if expect_inheritable {
                assert!(dacl.all_aces_inheritable, "{}: {dacl:?}", target.display());
            }
        }
    }

    #[test]
    fn write_and_open_preview_rejects_non_html_oversized_and_cleans_on_launch_error() {
        let tracker = ArtifactPreviewFiles::default();
        let ok_opener: BrowserLauncher = Arc::new(|_| Ok(()));

        let mut svg = html_revision("<svg/>");
        svg.kind = ArtifactKind::Svg;
        assert!(write_and_open_preview(&tracker, &ok_opener, &svg, false).is_err());

        let huge = html_revision(&"x".repeat(MAX_HTML_PREVIEW_BYTES + 1));
        assert!(write_and_open_preview(&tracker, &ok_opener, &huge, false).is_err());

        let failed_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&failed_path);
        let fail_opener: BrowserLauncher = Arc::new(move |target| {
            *capture.lock().unwrap() = Some(PathBuf::from(target));
            Err(std::io::Error::other("no browser"))
        });
        let valid = html_revision("<h1>Test</h1>");
        assert!(write_and_open_preview(&tracker, &fail_opener, &valid, false).is_err());
        let path = failed_path.lock().unwrap().clone().expect("path passed");
        assert!(
            !path.exists(),
            "temp file must be deleted when browser launch fails"
        );
        tracker.cleanup();
    }

    #[test]
    fn preview_files_respect_cap_and_reject_writes_after_cleanup() {
        let tracker = ArtifactPreviewFiles::default();
        let ok_opener: BrowserLauncher = Arc::new(|_| Ok(()));
        let mut paths = Vec::new();
        for idx in 0..(MAX_PREVIEW_FILES + 4) {
            let rev = html_revision(&format!("<p>{idx}</p>"));
            paths.push(write_and_open_preview(&tracker, &ok_opener, &rev, false).expect("preview"));
        }
        assert!(!paths[0].exists(), "oldest preview file should be evicted");
        assert!(
            paths[MAX_PREVIEW_FILES + 3].exists(),
            "newest preview file should remain until shutdown"
        );

        tracker.cleanup();
        for path in &paths {
            assert!(!path.exists());
        }
        let after = html_revision("<p>late</p>");
        assert!(write_and_open_preview(&tracker, &ok_opener, &after, false).is_err());
    }

    #[test]
    fn parse_preview_dir_pid_validates_strict_format() {
        let token = "0123456789abcdef0123456789abcdef";
        assert_eq!(
            parse_preview_dir_pid(&format!("shale-preview-42-{token}")),
            Some(42)
        );
        assert_eq!(
            parse_preview_dir_pid(&format!("shale-preview-0-{token}")),
            None
        );
        assert_eq!(
            parse_preview_dir_pid(&format!("shale-preview--{token}")),
            None
        );
        assert_eq!(parse_preview_dir_pid("shale-preview-42-short"), None);
        assert_eq!(
            parse_preview_dir_pid("shale-preview-42-0123456789abcdef0123456789abcdeg"),
            None
        );
        assert_eq!(parse_preview_dir_pid(&format!("other-42-{token}")), None);
        assert_eq!(
            parse_preview_dir_pid(&format!("shale-preview-99999999999999-{token}")),
            None
        );
    }

    #[test]
    fn sweep_orphaned_preview_dirs_removes_only_dead_pid_real_dirs() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path();
        let token = |suffix: &str| format!("0123456789abcdef0123456789ab{suffix}");

        let dead_dir = base.join(format!("shale-preview-111-{}", token("0001")));
        let live_dir = base.join(format!("shale-preview-222-{}", token("0002")));
        let self_dir = base.join(format!("shale-preview-333-{}", token("0003")));
        let unrelated_dir = base.join(format!("other-111-{}", token("0004")));
        let bad_token_dir = base.join("shale-preview-111-not-a-hex-token");
        let zero_pid_dir = base.join(format!("shale-preview-0-{}", token("0005")));
        let regular_file = base.join(format!("shale-preview-111-{}", token("0006")));

        for dir in [
            &dead_dir,
            &live_dir,
            &self_dir,
            &unrelated_dir,
            &bad_token_dir,
            &zero_pid_dir,
        ] {
            fs::create_dir(dir).expect("create dir");
        }
        fs::write(dead_dir.join("preview-1.html"), "<p>stale</p>").expect("write stale");
        fs::write(&regular_file, "file").expect("write regular file");

        #[cfg(unix)]
        let symlink_target = {
            let target = base.join("keep-target");
            fs::create_dir(&target).expect("create target");
            fs::write(target.join("keep.txt"), "keep").expect("write keep");
            let link = base.join(format!("shale-preview-111-{}", token("0007")));
            std::os::unix::fs::symlink(&target, &link).expect("create symlink");
            (link, target)
        };

        let removed = sweep_orphaned_preview_dirs_in(base, 333, |pid, _| pid == 222);
        assert_eq!(removed, 1);
        assert!(!dead_dir.exists(), "dead PID dir must be removed");
        assert!(live_dir.exists(), "live PID dir must be preserved");
        assert!(self_dir.exists(), "current PID dir must be preserved");
        assert!(unrelated_dir.exists(), "unrelated dir must be preserved");
        assert!(
            bad_token_dir.exists(),
            "non-matching token must be preserved"
        );
        assert!(zero_pid_dir.exists(), "PID 0 dir must be preserved");
        assert!(regular_file.exists(), "regular file must be preserved");

        #[cfg(unix)]
        {
            assert!(symlink_target.0.symlink_metadata().is_ok());
            assert!(symlink_target.1.join("keep.txt").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn is_pid_alive_checks_self_zero_and_reaped_child() {
        assert!(is_pid_alive(std::process::id()));
        assert!(is_pid_alive(0));
        assert!(is_pid_alive(u32::MAX));

        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn short-lived child");
        let dead_pid = child.id();
        let _ = child.wait().expect("wait for child");
        assert!(!is_pid_alive(dead_pid), "reaped child PID should be dead");
    }

    #[cfg(unix)]
    #[test]
    fn should_keep_unix_preview_dir_requires_matching_uid_and_dead_pid() {
        let root = tempfile::tempdir().expect("tempdir");
        let token = "0123456789abcdef0123456789abcdef";
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn short-lived child");
        let dead_pid = child.id();
        let _ = child.wait().expect("wait for child");

        let dir = root
            .path()
            .join(format!("shale-preview-{dead_pid}-{token}"));
        fs::create_dir(&dir).expect("create dir");
        let meta = fs::symlink_metadata(&dir).expect("metadata");
        let current_uid = current_effective_uid();

        // Directory owned by another UID must be kept even when the PID is dead.
        assert!(should_keep_unix_preview_dir(
            dead_pid,
            &meta,
            current_uid.wrapping_add(1),
        ));
        assert_eq!(
            sweep_orphaned_preview_dirs_in(root.path(), std::process::id(), |pid, m| {
                should_keep_unix_preview_dir(pid, m, current_uid.wrapping_add(1))
            }),
            0
        );
        assert!(dir.exists(), "directory owned by another UID must remain");

        // Directory owned by the current UID with a dead PID is swept.
        assert!(!should_keep_unix_preview_dir(dead_pid, &meta, current_uid));
        assert_eq!(
            sweep_orphaned_preview_dirs_in(root.path(), std::process::id(), |pid, m| {
                should_keep_unix_preview_dir(pid, m, current_uid)
            }),
            1
        );
        assert!(!dir.exists(), "owned dead-PID directory must be swept");
    }

    #[cfg(windows)]
    #[test]
    fn probe_windows_pid_alive_checks_self_zero_and_exited_child() {
        assert_eq!(probe_windows_pid_alive(std::process::id()), Some(true));
        assert_eq!(probe_windows_pid_alive(0), Some(true));

        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn short-lived child");
        let dead_pid = child.id();
        let _ = child.wait().expect("wait for child");
        assert_eq!(
            probe_windows_pid_alive(dead_pid),
            Some(false),
            "exited child PID should be reported dead"
        );
    }
}
