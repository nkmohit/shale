//! Sandboxed temporary HTML artifact previews opened in the OS default browser.
//!
//! Writes untrusted HTML revisions to a private (`0o700` dir, `0o600` file on Unix)
//! session temporary directory wrapped in a strict CSP meta tag, with
//! `<meta http-equiv="refresh">` neutralized, inside a static opaque-origin
//! `<iframe sandbox="" referrerpolicy="no-referrer" srcdoc="...">`.
//! Scripts are disabled by default because CSP `default-src 'none'` cannot block
//! script-driven self-navigation. All created files and the session directory are
//! removed on engine shutdown, and orphaned directories from dead PIDs are swept
//! at startup.

use std::collections::VecDeque;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use shale_core::{ArtifactKind, ArtifactRevision, MessageId, NotificationLevel};
use shale_mcp::BrowserLauncher;

use super::EngineState;
use super::scheduler::BackgroundTaskKey;

/// Content Security Policy injected into every HTML preview wrapper document.
///
/// Static-safe policy: allows inline styles and `data:` images while blocking
/// scripts, network fetches, external assets, `<base>` hijacking, and form
/// submissions. Note that CSP alone cannot block all browser navigation (such
/// as user-clicked links); scripts are also disabled via `sandbox=""` and
/// `<meta http-equiv="refresh">` tags are neutralized.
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

/// Maximum nested `<iframe srcdoc="...">` depth scanned for `<meta http-equiv="refresh">`.
const MAX_SRCDOC_SANITIZE_DEPTH: usize = 4;

/// Maximum attempts to create a collision-free private temp directory or file.
const MAX_CREATE_ATTEMPTS: usize = 16;

/// Prefix shared by per-process temporary HTML preview directories.
const PREVIEW_DIR_PREFIX: &str = "shale-preview-";

/// Expected hex length of a simple UUID token in a preview directory name.
const PREVIEW_DIR_TOKEN_LEN: usize = 32;

/// Conservative age fallback on non-Unix platforms without POSIX `kill(pid, 0)`.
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
    /// Returns the session's private preview directory, creating it with mode `0o700`
    /// on Unix on first use. Returns `None` if cleanup has already started.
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

/// Removes orphaned `shale-preview-<pid>-<token>` directories inside `base_dir`
/// whose owning PID is neither `current_pid` nor considered alive by `is_alive`.
///
/// Strictly validates the directory name format and verifies via
/// `symlink_metadata` that the entry is a real directory (not a symlink or file)
/// before calling `remove_dir_all`.
fn sweep_orphaned_preview_dirs_in(
    base_dir: &Path,
    current_pid: u32,
    is_alive: impl Fn(u32, &fs::Metadata) -> bool,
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
        if is_alive(pid, &meta) {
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
/// On Unix, process liveness is checked via `kill(pid, 0)`. On other platforms,
/// directories belonging to another PID are removed only once older than
/// `ORPHAN_PREVIEW_MIN_AGE`.
pub(super) fn sweep_orphaned_preview_dirs() {
    let base_dir = std::env::temp_dir();
    let current_pid = std::process::id();
    #[cfg(unix)]
    let removed =
        sweep_orphaned_preview_dirs_in(&base_dir, current_pid, |pid, _| is_pid_alive(pid));
    #[cfg(not(unix))]
    let removed = sweep_orphaned_preview_dirs_in(&base_dir, current_pid, |_pid, meta| {
        meta.modified()
            .ok()
            .and_then(|mtime| mtime.elapsed().ok())
            .is_none_or(|age| age < ORPHAN_PREVIEW_MIN_AGE)
    });
    if removed > 0 {
        tracing::info!(removed, "swept orphaned temporary HTML preview directories");
    }
}

fn create_private_temp_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..MAX_CREATE_ATTEMPTS {
        let token = MessageId::new().as_uuid().simple();
        let candidate = base.join(format!("{PREVIEW_DIR_PREFIX}{pid}-{token}"));
        let mut builder = DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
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
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = match options.open(&candidate) {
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
/// CSP meta tag, neutralizes `<meta http-equiv="refresh">` tags (including
/// inside nested `<iframe srcdoc="...">`), and embeds the payload inside an
/// opaque-origin `<iframe referrerpolicy="no-referrer" srcdoc="...">`.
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
    let sanitized_html = neutralize_meta_refresh(raw_html);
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
    name_lower: String,
    raw_value_start: usize,
    raw_value_end: usize,
    inner_value: &'a str,
    unquoted: bool,
}

struct ScannedTag<'a> {
    end: usize,
    attrs: Vec<ParsedAttr<'a>>,
    /// Byte offset of the first `>` encountered inside a quoted attribute value,
    /// if any. Used to avoid skipping past an outer tag boundary when a decoy
    /// `<meta` or `<iframe` appears inside another element's attribute or RCDATA.
    first_gt_in_quotes: Option<usize>,
}

/// Parses attributes of an HTML start tag starting after its tag name, returning
/// the byte offset immediately after `>` (or `bytes.len()` if unclosed), the
/// parsed attributes, and the first `>` seen inside a quoted value.
fn scan_start_tag_attrs(html: &str, mut i: usize) -> ScannedTag<'_> {
    let bytes = html.as_bytes();
    let mut attrs = Vec::new();
    let mut first_gt_in_quotes = None;
    while let Some(&b) = bytes.get(i) {
        if is_html_whitespace(b) || b == b'/' {
            i += 1;
            continue;
        }
        if b == b'>' {
            return ScannedTag {
                end: i + 1,
                attrs,
                first_gt_in_quotes,
            };
        }
        let name_start = i;
        while let Some(&nb) = bytes.get(i) {
            if is_html_whitespace(nb) || matches!(nb, b'=' | b'/' | b'>') {
                break;
            }
            i += 1;
        }
        let name_lower = html.get(name_start..i).unwrap_or("").to_ascii_lowercase();
        while bytes.get(i).is_some_and(|&wb| is_html_whitespace(wb)) {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            attrs.push(ParsedAttr {
                name_lower,
                raw_value_start: i,
                raw_value_end: i,
                inner_value: "",
                unquoted: true,
            });
            continue;
        }
        i += 1; // skip '='
        while bytes.get(i).is_some_and(|&wb| is_html_whitespace(wb)) {
            i += 1;
        }
        let raw_value_start = i;
        match bytes.get(i).copied() {
            Some(quote @ (b'"' | b'\'')) => {
                i += 1;
                let inner_start = i;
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
                attrs.push(ParsedAttr {
                    name_lower,
                    raw_value_start,
                    raw_value_end: i,
                    inner_value: html.get(inner_start..inner_end).unwrap_or(""),
                    unquoted: false,
                });
            }
            Some(b'>') => {
                attrs.push(ParsedAttr {
                    name_lower,
                    raw_value_start,
                    raw_value_end: i,
                    inner_value: "",
                    unquoted: true,
                });
                return ScannedTag {
                    end: i + 1,
                    attrs,
                    first_gt_in_quotes,
                };
            }
            Some(_) => {
                let inner_start = i;
                while let Some(&vb) = bytes.get(i) {
                    if is_html_whitespace(vb) || vb == b'>' {
                        break;
                    }
                    i += 1;
                }
                attrs.push(ParsedAttr {
                    name_lower,
                    raw_value_start,
                    raw_value_end: i,
                    inner_value: html.get(inner_start..i).unwrap_or(""),
                    unquoted: true,
                });
            }
            None => {
                attrs.push(ParsedAttr {
                    name_lower,
                    raw_value_start,
                    raw_value_end: i,
                    inner_value: "",
                    unquoted: true,
                });
            }
        }
    }
    ScannedTag {
        end: bytes.len(),
        attrs,
        first_gt_in_quotes,
    }
}

/// Performs a single-pass decode of numeric HTML character references and the
/// named entities relevant to `http-equiv="refresh"` and nested `srcdoc`.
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
        if let Some((ch, consumed)) = decode_entity_at(input, amp) {
            out.push(ch);
            i = amp + consumed;
        } else {
            out.push('&');
            i = amp + 1;
        }
    }
    out
}

fn decode_entity_at(input: &str, amp: usize) -> Option<(char, usize)> {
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
        let ch = if value == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(value).unwrap_or('\u{FFFD}')
        };
        let has_semi = digits_src.as_bytes().get(digit_len) == Some(&b';');
        let prefix_len = if is_hex { 3 } else { 2 }; // "&#x" or "&#"
        return Some((ch, prefix_len + digit_len + usize::from(has_semi)));
    }
    let named: &[(&str, char)] = &[
        ("amp;", '&'),
        ("lt;", '<'),
        ("gt;", '>'),
        ("quot;", '"'),
        ("apos;", '\''),
        ("Tab;", '\t'),
        ("NewLine;", '\n'),
    ];
    for &(entity, ch) in named {
        if rest.starts_with(entity) {
            return Some((ch, 1 + entity.len()));
        }
    }
    // Common case-insensitive aliases for markup delimiters.
    for &(entity, ch) in &[("AMP;", '&'), ("LT;", '<'), ("GT;", '>'), ("QUOT;", '"')] {
        if rest.starts_with(entity) {
            return Some((ch, 1 + entity.len()));
        }
    }
    // HTML5 legacy semicolon-less named character references in attribute values
    // (decoded unless immediately followed by `=` or an ASCII alphanumeric).
    for &(entity, ch) in &[
        ("amp", '&'),
        ("lt", '<'),
        ("gt", '>'),
        ("quot", '"'),
        ("AMP", '&'),
        ("LT", '<'),
        ("GT", '>'),
        ("QUOT", '"'),
    ] {
        if let Some(after) = rest.strip_prefix(entity) {
            let blocked_in_attr = after
                .as_bytes()
                .first()
                .is_some_and(|&b| b == b'=' || b.is_ascii_alphanumeric());
            if !blocked_in_attr {
                return Some((ch, 1 + entity.len()));
            }
        }
    }
    None
}

fn is_meta_refresh_tag(attrs: &[ParsedAttr<'_>], tag_end: usize, html: &str) -> bool {
    let closed_with_gt = tag_end > 0 && html.as_bytes().get(tag_end - 1) == Some(&b'>');
    attrs.iter().any(|attr| {
        if attr.name_lower != "http-equiv" {
            return false;
        }
        let decoded = decode_html_entities_single_pass(attr.inner_value);
        let trimmed =
            decoded.trim_matches(|ch: char| ch.is_ascii() && is_html_whitespace(ch as u8));
        if trimmed.eq_ignore_ascii_case("refresh") {
            return true;
        }
        // Defensively catch unquoted `http-equiv=refresh/>`.
        attr.unquoted
            && closed_with_gt
            && attr.raw_value_end + 1 == tag_end
            && trimmed
                .strip_suffix('/')
                .is_some_and(|v| v.eq_ignore_ascii_case("refresh"))
    })
}

/// Neutralizes `<meta http-equiv="refresh">` tags in HTML previews, including
/// nested `<iframe srcdoc="...">` payloads up to [`MAX_SRCDOC_SANITIZE_DEPTH`].
///
/// Intentionally does not skip `<!-- ... -->` comment spans so that unclosed
/// `<!--` tokens inside RCDATA/RAWTEXT elements (`<title>`, `<textarea>`,
/// `<style>`, `<script>`) or attribute values cannot mask a real `<meta>` tag.
fn neutralize_meta_refresh(html: &str) -> String {
    neutralize_meta_refresh_depth(html, 0)
}

fn neutralize_meta_refresh_depth(html: &str, depth: usize) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_lt) = bytes
            .get(i..)
            .and_then(|s| s.iter().position(|&b| b == b'<'))
        else {
            if let Some(tail) = html.get(i..) {
                out.push_str(tail);
            }
            break;
        };
        let lt = i + rel_lt;
        if let Some(text) = html.get(i..lt) {
            out.push_str(text);
        }
        let first_after = bytes.get(lt + 1).copied().map(|b| b.to_ascii_lowercase());
        if matches!(first_after, Some(b'm' | b'i')) {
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
                let tag_name = html.get(lt + 1..name_end).unwrap_or("");
                if tag_name.eq_ignore_ascii_case("meta") {
                    let tag = scan_start_tag_attrs(html, name_end);
                    if is_meta_refresh_tag(&tag.attrs, tag.end, html) {
                        i = tag.end;
                        continue;
                    }
                    let resume = tag.first_gt_in_quotes.map_or(tag.end, |gt| gt + 1);
                    if let Some(raw_chunk) = html.get(lt..resume) {
                        out.push_str(raw_chunk);
                    }
                    i = resume;
                    continue;
                }
                if tag_name.eq_ignore_ascii_case("iframe") {
                    let tag = scan_start_tag_attrs(html, name_end);
                    let mut cursor = lt;
                    let mut rewrote = false;
                    for attr in &tag.attrs {
                        if attr.name_lower != "srcdoc" {
                            continue;
                        }
                        if depth >= MAX_SRCDOC_SANITIZE_DEPTH {
                            if let Some(chunk) = html.get(cursor..attr.raw_value_start) {
                                out.push_str(chunk);
                            }
                            out.push_str("\"\"");
                            cursor = attr.raw_value_end;
                            rewrote = true;
                        } else {
                            let decoded = decode_html_entities_single_pass(attr.inner_value);
                            let sanitized = neutralize_meta_refresh_depth(&decoded, depth + 1);
                            if sanitized != decoded {
                                if let Some(chunk) = html.get(cursor..attr.raw_value_start) {
                                    out.push_str(chunk);
                                }
                                out.push('"');
                                out.push_str(&escape_html_attr(&sanitized));
                                out.push('"');
                                cursor = attr.raw_value_end;
                                rewrote = true;
                            }
                        }
                    }
                    if rewrote {
                        // Resume immediately after the last rewritten `srcdoc` value so
                        // trailing unmatched quotes in decoy tags cannot swallow later tags.
                        i = cursor;
                        continue;
                    }
                    let resume = tag.first_gt_in_quotes.map_or(tag.end, |gt| gt + 1);
                    if let Some(raw_chunk) = html.get(lt..resume) {
                        out.push_str(raw_chunk);
                    }
                    i = resume;
                    continue;
                }
            }
        }
        out.push('<');
        i = lt + 1;
    }
    out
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
    fn neutralize_meta_refresh_handles_obfuscations_bypasses_and_nested_srcdoc() {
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
            let out = neutralize_meta_refresh(case);
            assert!(
                !out.to_ascii_lowercase().contains("evil.example"),
                "expected meta refresh neutralized for {case:?}, got {out:?}"
            );
        }

        // Benign meta tags and comments stay intact.
        let benign = "<!-- layout header -->\
                      <meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">";
        assert_eq!(neutralize_meta_refresh(benign), benign);

        // Excessively nested iframe srcdoc is emptied defensively.
        let mut deep =
            "<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">".to_owned();
        for _ in 0..=MAX_SRCDOC_SANITIZE_DEPTH {
            deep = format!("<iframe srcdoc=\"{}\"></iframe>", escape_html_attr(&deep));
        }
        let cleaned = neutralize_meta_refresh(&deep);
        assert!(
            !cleaned.to_ascii_lowercase().contains("evil.example"),
            "deeply nested srcdoc must be neutralized: {cleaned}"
        );

        // Clean iframe srcdoc is preserved verbatim.
        let clean_iframe = "<iframe srcdoc=\"&lt;p&gt;Safe&lt;/p&gt;\"></iframe>";
        assert_eq!(neutralize_meta_refresh(clean_iframe), clean_iframe);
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

        let dir = path.parent().expect("parent").to_path_buf();
        tracker.cleanup();
        assert!(!path.exists(), "cleanup must delete preview file");
        assert!(!dir.exists(), "cleanup must delete preview directory");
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
}
