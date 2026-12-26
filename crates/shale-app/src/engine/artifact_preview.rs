//! Sandboxed temporary HTML artifact previews opened in the OS default browser.
//!
//! Writes untrusted HTML revisions to a private (`0o700` dir, `0o600` file on Unix)
//! session temporary directory wrapped in a strict CSP meta tag and an opaque-origin
//! `<iframe sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="...">`.
//! All created files and the session directory are removed on engine shutdown.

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
/// Allows inline scripts, inline styles, and `data:` images so self-contained
/// artifacts work while blocking network fetches, external assets, `<base>`
/// hijacking, and form exfiltration.
pub(super) const HTML_PREVIEW_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';";

/// Maximum raw HTML artifact size accepted for browser preview (10 MiB).
pub(super) const MAX_HTML_PREVIEW_BYTES: usize = 10 * 1024 * 1024;

/// Maximum preview files retained per engine session before evicting the oldest.
const MAX_PREVIEW_FILES: usize = 32;

/// Maximum characters copied from an artifact's `<title>` into the wrapper document.
const MAX_WRAPPER_TITLE_CHARS: usize = 120;

/// Maximum attempts to create a collision-free private temp directory or file.
const MAX_CREATE_ATTEMPTS: usize = 16;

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

fn create_private_temp_dir() -> std::io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..MAX_CREATE_ATTEMPTS {
        let token = MessageId::new().as_uuid().simple();
        let candidate = base.join(format!("shale-preview-{pid}-{token}"));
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

/// Wraps untrusted artifact HTML inside a host document that enforces
/// [`HTML_PREVIEW_CSP`] and embeds the payload inside an opaque-origin
/// `<iframe sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="...">`.
#[must_use]
pub(super) fn wrap_html_preview(raw_html: &str, fallback_title: &str) -> String {
    let raw_title = extract_html_title(raw_html).unwrap_or_else(|| fallback_title.to_owned());
    let escaped_title = escape_html_attr(&truncate_clean_title(&raw_title));
    let escaped_srcdoc = escape_html_attr(raw_html);
    format!(
        "<!DOCTYPE html>\n\
<html>\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"{HTML_PREVIEW_CSP}\">\n\
<meta name=\"referrer\" content=\"no-referrer\">\n\
<title>{escaped_title}</title>\n\
<style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;background:#fff;}}iframe{{border:0;width:100%;height:100%;display:block;}}</style>\n\
</head>\n\
<body>\n\
<iframe sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\" title=\"{escaped_title}\" srcdoc=\"{escaped_srcdoc}\"></iframe>\n\
</body>\n\
</html>\n"
    )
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
    let wrapped = wrap_html_preview(&revision.content, &revision.title);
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
pub(super) fn dispatch_preview_artifact(state: &Arc<EngineState>, revision: ArtifactRevision) {
    let s = Arc::clone(state);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(
        &(
            revision.message_id,
            revision.block_index,
            revision.version,
            &revision.content,
        ),
        &mut hasher,
    );
    let task_key = BackgroundTaskKey::PreviewArtifact(std::hash::Hasher::finish(&hasher));
    if !state.try_spawn_background_task(task_key, move |_cancel| async move {
        let preview_files = Arc::clone(&s.preview_files);
        let opener = s.config.browser_opener.launcher();
        let title = revision.title.clone();
        let res = tokio::task::spawn_blocking(move || {
            write_and_open_preview(&preview_files, &opener, &revision)
        })
        .await;
        match res {
            Ok(Ok(_path)) => {
                s.notify(
                    NotificationLevel::Info,
                    "Opened HTML Preview",
                    format!("Opened sandboxed preview of {title} in your browser."),
                );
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
    fn wrap_html_preview_injects_strict_csp_and_sandboxed_srcdoc() {
        let payload = "<!doctype html><html><head><title>Hi \"There\"</title></head><body><h1>Hello</h1><iframe src=\"https://evil.example\"></iframe><script>fetch('https://evil.example')</script></body></html>";
        let wrapped = wrap_html_preview(payload, "fallback.html");

        assert!(
            wrapped.contains(&format!(
                "<meta http-equiv=\"Content-Security-Policy\" content=\"{HTML_PREVIEW_CSP}\">"
            )),
            "wrapper must contain strict CSP meta tag: {wrapped}"
        );
        assert!(wrapped.contains("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:"));
        assert!(wrapped.contains("base-uri 'none'"));
        assert!(wrapped.contains("form-action 'none'"));
        assert!(wrapped.contains("<meta name=\"referrer\" content=\"no-referrer\">"));
        assert!(
            wrapped.contains("<iframe sandbox=\"allow-scripts\" referrerpolicy=\"no-referrer\"")
        );
        assert!(!wrapped.contains("allow-same-origin"));
        assert!(!wrapped.contains("allow-top-navigation"));
        assert!(!wrapped.contains("allow-popups"));
        assert!(!wrapped.contains("allow-forms"));
        // Inner payload must be attribute-escaped so `</iframe>` or quotes cannot break out.
        assert!(
            wrapped.contains("&lt;iframe src=&quot;https://evil.example&quot;&gt;&lt;/iframe&gt;")
        );
        assert!(!wrapped.contains("<iframe src=\"https://evil.example\">"));
        assert!(wrapped.contains("<title>Hi &quot;There&quot;</title>"));
    }

    #[test]
    fn extract_html_title_ignores_title_prefix_tags_and_escapes_control_chars() {
        assert_eq!(extract_html_title("<titlebar>No</titlebar>"), None);
        assert_eq!(
            extract_html_title("<TITLE lang=\"en\">  Demo\nPage </title>"),
            Some("Demo\nPage".to_owned())
        );
        let wrapped = wrap_html_preview("<title>Bad\u{0007}Title</title><p>ok</p>", "fb");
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
        let path = write_and_open_preview(&tracker, &opener, &rev).expect("preview written");
        assert_eq!(opened.lock().unwrap().as_ref(), Some(&path));
        assert!(path.exists());

        let contents = fs::read_to_string(&path).expect("read written preview");
        assert!(contents.contains(HTML_PREVIEW_CSP));
        assert!(contents.contains("sandbox=\"allow-scripts\""));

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
        assert!(write_and_open_preview(&tracker, &ok_opener, &svg).is_err());

        let huge = html_revision(&"x".repeat(MAX_HTML_PREVIEW_BYTES + 1));
        assert!(write_and_open_preview(&tracker, &ok_opener, &huge).is_err());

        let failed_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let capture = Arc::clone(&failed_path);
        let fail_opener: BrowserLauncher = Arc::new(move |target| {
            *capture.lock().unwrap() = Some(PathBuf::from(target));
            Err(std::io::Error::other("no browser"))
        });
        let valid = html_revision("<h1>Test</h1>");
        assert!(write_and_open_preview(&tracker, &fail_opener, &valid).is_err());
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
            paths.push(write_and_open_preview(&tracker, &ok_opener, &rev).expect("preview"));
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
        assert!(write_and_open_preview(&tracker, &ok_opener, &after).is_err());
    }
}
