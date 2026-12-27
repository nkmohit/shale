//! Universal chat history migration and import suite for Shale.
//!
//! Supports automatic format detection and clean-room parsing for user-exported
//! archives from:
//! * **ChatGPT** (`conversations.json` and sharded `conversations-NNN.json` directories)
//! * **Claude** (`conversations.json` with `chat_messages` arrays)
//! * **Cherry Studio** (`indexedDB` backup JSON and flat `topics`/`conversations` exports)
//! * **Chatbox** (V1 JSON, V2 and V3 backups as ZIP or extracted folder, and older
//!   `chat-sessions` JSON; settings/secrets are never read)
//! * **Open WebUI** (chat exports, preserving branching trees in `chat.history.messages`)
//! * **Shale native JSON** (lossless round-trip of [`crate::export_conversation_json`])
//! * **Markdown** (`# Title` with `## User` / `## Assistant` or `**User:**` / `**Assistant:**` turns)
//! * **JSONL** (per-line `{ role, content, ... }` turns or fine-tuning `{ messages: [...] }` records)
//!
//! All imports enforce strict input byte size, JSON nesting depth, and total
//! message count bounds, validate timestamps and roles, deduplicate existing
//! conversations (a newer Shale JSON export adds its new messages to them), and persist atomically inside SQLite WAL transactions with
//! automatic FTS5 full-text indexing.
//!
//! ChatGPT files and directories are the exception: they routinely exceed the
//! byte bound, so they are delegated to the streaming importer in
//! [`crate::import_chatgpt`], which bounds and commits each conversation
//! separately instead of buffering the whole archive.
//!
//! The JSON of other apps is held as text and parsed one entry at a time (see `raw_json`),
//! because a parsed [`serde_json::Value`] takes several times the memory of its text.

mod attachments;
mod chatbox;
mod cherry;
mod claude;
pub(crate) mod common;
mod detect;
mod jsonl;
mod markdown;
mod materialize;
mod openwebui;
mod persist;
mod raw_json;
mod reasoning;
mod shale;
mod types;
mod zip;

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::ConversationTree;

use crate::db::{Store, open_regular_file_nofollow};
use crate::error::{StoreError, StoreResult};
use crate::import_chatgpt::{
    StreamEvent, already_stored_warning, collect_input_files, import_chatgpt_in_tx,
    skip_bom_and_whitespace, stream_export_files, stream_export_open_file,
};
use crate::library::refuse_library_file;

use chatbox::{SessionLayout, parse_chatbox, parse_chatbox_session_file};
use cherry::parse_cherry_studio;
use claude::parse_claude;
use common::{
    JsonLimits, ParsedConversation, check_json_depth, check_json_limits, strip_utf8_bom,
    trim_leading_ws,
};
use jsonl::parse_jsonl;
use markdown::parse_markdown;
pub(crate) use markdown::update_fence_state;
use materialize::materialize_conversation;
use openwebui::parse_open_webui;
use persist::shortened;
pub(crate) use persist::{MergedPosition, PersistNotes, persist_tree_tx, quoted_title};
use shale::parse_shale_json;
use zip::{EntryError, ZipReader, has_zip_signature};

pub(crate) use types::MAX_SHALE_JSON_STRUCTURE;

pub use detect::detect_import_format;
pub use types::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport, ImportSourceFormat,
    MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES, MAX_SHALE_JSON_IMPORT_BYTES,
};

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

impl Store {
    /// Auto-detects the source format (unless overridden in `options`), validates
    /// size/depth/message-count bounds, parses the export, and persists all
    /// conversations atomically in a SQLite WAL transaction with FTS5 indexing.
    ///
    /// ChatGPT paths are streamed and committed per conversation instead; see
    /// [`Store::import_auto_path_with_progress_cancellable`].
    pub fn import_auto<'a>(
        &self,
        input: impl Into<ImportInput<'a>>,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, input, options)
    }

    /// Convenience wrapper around [`Store::import_auto`] for any [`Read`] source.
    pub fn import_auto_reader<R: Read>(
        &self,
        reader: R,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, ImportInput::reader(reader), options)
    }

    /// Convenience wrapper around [`Store::import_auto`] for a filesystem path.
    pub fn import_auto_path(
        &self,
        path: impl AsRef<Path>,
        options: ImportOptions,
    ) -> StoreResult<ImportReport> {
        import_auto(self, ImportInput::path(path.as_ref()), options)
    }

    /// Like [`Store::import_auto_path`], reporting running totals through
    /// `progress` and stopping when `cancel` is set.
    ///
    /// ChatGPT files and directories commit one conversation at a time. They
    /// report progress every few conversations. An error after some of them were
    /// processed is [`StoreError::ImportInterrupted`], which says how much was kept.
    /// When cancelled they
    /// return `Ok` with [`ImportReport::cancelled`] set, and every conversation
    /// committed so far is kept. Other formats are parsed before anything is saved: `cancel`
    /// is only checked before parsing starts, and `progress` is not called.
    pub fn import_auto_path_with_progress_cancellable(
        &self,
        path: impl AsRef<Path>,
        options: ImportOptions,
        cancel: &AtomicBool,
        mut progress: impl FnMut(&ImportReport),
    ) -> StoreResult<ImportReport> {
        import_path(self, path.as_ref(), options, cancel, &mut progress)
    }

    /// Imports an already-opened regular `file` without reopening `path_hint`,
    /// closing symlink and rename TOCTOU windows between caller verification and parsing.
    ///
    /// `path_hint` is used only for format/extension hints (`.zip`) and fallback
    /// conversation titles; all bytes are read exclusively from `file`.
    pub fn import_auto_open_file_with_progress_cancellable(
        &self,
        file: File,
        path_hint: impl AsRef<Path>,
        options: ImportOptions,
        cancel: &AtomicBool,
        mut progress: impl FnMut(&ImportReport),
    ) -> StoreResult<ImportReport> {
        import_open_file(
            self,
            file,
            path_hint.as_ref(),
            options,
            cancel,
            &mut progress,
        )
    }
}

/// Auto-detects the export format and imports conversations into `store`.
pub fn import_auto<'a>(
    store: &Store,
    input: impl Into<ImportInput<'a>>,
    options: ImportOptions,
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    match input.into() {
        ImportInput::Path(path) => {
            import_path(store, path, options, &AtomicBool::new(false), &mut |_| {})
        }
        ImportInput::Bytes(bytes) => {
            let max_bytes = if bytes.len() > max_bytes {
                byte_limit_for(bytes, &options)
            } else {
                max_bytes
            };
            if bytes.len() > max_bytes {
                return Err(StoreError::Import(format!(
                    "input size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
                    bytes.len()
                )));
            }
            import_bytes(
                store,
                Cow::Borrowed(bytes),
                &options,
                max_depth,
                max_messages,
            )
        }
        ImportInput::Reader(reader) => {
            let bytes = read_input_bounded(reader, max_bytes, &options)?;
            import_bytes(store, Cow::Owned(bytes), &options, max_depth, max_messages)
        }
    }
}

/// Convenience free function for importing from any [`Read`] source.
pub fn import_auto_reader<R: Read>(
    store: &Store,
    reader: R,
    options: ImportOptions,
) -> StoreResult<ImportReport> {
    import_auto(store, ImportInput::reader(reader), options)
}

/// Convenience free function for importing from a filesystem path.
pub fn import_auto_file(
    store: &Store,
    path: impl AsRef<Path>,
    options: ImportOptions,
) -> StoreResult<ImportReport> {
    import_auto(store, ImportInput::path(path.as_ref()), options)
}

fn import_path(
    store: &Store,
    path: &Path,
    options: ImportOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to import symbolic link: {}", path.display()),
        )));
    }
    if meta.is_dir() {
        if !has_chatgpt_shards(path)? {
            let sessions = chatbox_session_files(path)?;
            if sessions.is_empty() {
                return Err(StoreError::Import(format!(
                    "no conversations*.json or Chatbox session files found in {}",
                    path.display()
                )));
            }
            return import_chatbox_sessions(
                store,
                sessions,
                |path, remaining| {
                    let (file, _) =
                        open_regular_file_nofollow(&path, None).map_err(StoreError::from)?;
                    Ok(read_bounded(file, remaining)?)
                },
                &options,
                cancel,
            );
        }
        if options.allows_chatgpt_streaming() {
            let files = collect_input_files(path)?;
            let format = match options.format_override {
                Some(format) => format,
                None => sniff_first_non_blank_file(&files)?,
            };
            ensure_directory_format(format)?;
            return stream_chatgpt_files(store, &files, options.optimize_fts, cancel, progress);
        }
        return import_directory(store, path, &options, max_bytes, max_depth, max_messages);
    }

    let (file, _) = open_regular_file_nofollow(path, None)?;
    import_open_file(store, file, path, options, cancel, progress)
}

fn import_open_file(
    store: &Store,
    mut file: File,
    path_hint: &Path,
    mut options: ImportOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to import non-regular file: {}",
                path_hint.display()
            ),
        )));
    }

    file.seek(SeekFrom::Start(0))?;
    let mut signature = Vec::with_capacity(4);
    file.by_ref().take(4).read_to_end(&mut signature)?;
    let has_zip_extension = path_hint
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if has_zip_extension || has_zip_signature(&signature) {
        // Read from the file directly: only session entries count towards the byte
        // limit, so bundled images do not make a backup too large.
        file.seek(SeekFrom::Start(0))?;
        return import_zip(store, file, &options, cancel);
    }

    // The size limit protects the whole-file parsers below, so classify the file
    // first and let ChatGPT exports of any size take the streaming importer.
    if options.allows_chatgpt_streaming() {
        let sniffed = match options.format_override {
            Some(format) => Ok(Some(format)),
            None => {
                file.seek(SeekFrom::Start(0))?;
                sniff_reader_format(&mut file)
            }
        };
        match sniffed {
            Ok(Some(ImportSourceFormat::ChatGpt)) => {
                file.seek(SeekFrom::Start(0))?;
                return stream_chatgpt_open_file(
                    store,
                    file,
                    options.optimize_fts,
                    cancel,
                    progress,
                );
            }
            Ok(Some(format)) => {
                if cancel.load(Ordering::Acquire) {
                    let mut report = ImportReport::new(format);
                    report.cancelled = true;
                    return Ok(report);
                }
                options.format_override = Some(format);
            }
            Ok(None) => return Err(StoreError::Import("import input is empty".to_owned())),
            // `import_bytes` detects a small file again and can name the real reason,
            // such as JSON that is nested too deeply.
            Err(err) if meta.len() > max_bytes as u64 => return Err(err),
            Err(_) => {}
        }
    }

    let max_bytes = if meta.len() > max_bytes as u64 {
        // Only an oversized file needs the look at its start that may raise its limit.
        // The extra bytes let the sniffer see that the content continues.
        file.seek(SeekFrom::Start(0))?;
        let mut start = Vec::new();
        file.by_ref()
            .take(2 * FORMAT_SNIFF_PREFIX_BYTES as u64)
            .read_to_end(&mut start)?;
        refuse_library_file(&start)?;
        byte_limit_for(&start, &options)
    } else {
        max_bytes
    };
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if meta.len() > max_bytes_u64 {
        return Err(StoreError::Import(format!(
            "input file size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
            meta.len()
        )));
    }
    if options.default_title.is_none()
        && let Some(stem) = path_hint.file_stem().and_then(|s| s.to_str())
    {
        let trimmed = stem.trim();
        if !trimmed.is_empty() {
            options.default_title = Some(trimmed.to_owned());
        }
    }
    file.seek(SeekFrom::Start(0))?;
    let bytes = read_input_bounded(file, max_bytes, &options)?;
    import_bytes(store, Cow::Owned(bytes), &options, max_depth, max_messages)
}

/// Detects the format of `reader` from a bounded prefix, or returns `None` when the
/// input holds nothing but whitespace.
fn sniff_reader_format<R: Read>(reader: R) -> StoreResult<Option<ImportSourceFormat>> {
    let mut reader = BufReader::new(reader);
    if skip_bom_and_whitespace(&mut reader)?.is_none() {
        return Ok(None);
    }
    // One byte past the sniff window tells `detect_import_format` that the
    // content is truncated, so it does not demand a complete JSON document.
    let mut prefix = Vec::with_capacity(FORMAT_SNIFF_PREFIX_BYTES + 1);
    reader
        .take(FORMAT_SNIFF_PREFIX_BYTES as u64 + 1)
        .read_to_end(&mut prefix)?;
    detect_import_format(&prefix).map(Some)
}

/// Detects the format of `path` from a bounded prefix, or returns `None` when the
/// file holds nothing but whitespace.
fn sniff_file_format(path: &Path) -> StoreResult<Option<ImportSourceFormat>> {
    let (file, _) = open_regular_file_nofollow(path, None)?;
    sniff_reader_format(file)
}

fn sniff_first_non_blank_file(files: &[PathBuf]) -> StoreResult<ImportSourceFormat> {
    for file in files {
        if let Some(format) = sniff_file_format(file)? {
            return Ok(format);
        }
    }
    Err(StoreError::Import(
        "all files in directory are empty".to_owned(),
    ))
}

fn ensure_directory_format(format: ImportSourceFormat) -> StoreResult<()> {
    if format != ImportSourceFormat::ChatGpt {
        return Err(StoreError::Import(format!(
            "directory shard import is only supported for ChatGPT exports (detected {format})"
        )));
    }
    Ok(())
}

/// Runs the streaming ChatGPT importer on `files` and translates its totals and
/// skip reasons into the universal [`ImportReport`].
fn stream_chatgpt_files(
    store: &Store,
    files: &[PathBuf],
    optimize_fts: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
    let result = stream_export_files(store, files, cancel, false, &mut |event| match event {
        StreamEvent::Progress(totals) => {
            report.set_chatgpt_totals(totals);
            progress(&report);
        }
        StreamEvent::SkippedInvalid(text) | StreamEvent::Warning(text) => {
            report.push_warning(text);
        }
    });
    finish_chatgpt_stream(store, report, result, optimize_fts)
}

/// Runs the streaming ChatGPT importer on a single already-opened verified `file`.
fn stream_chatgpt_open_file(
    store: &Store,
    file: File,
    optimize_fts: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
    let result = stream_export_open_file(store, file, cancel, false, &mut |event| match event {
        StreamEvent::Progress(totals) => {
            report.set_chatgpt_totals(totals);
            progress(&report);
        }
        StreamEvent::SkippedInvalid(text) | StreamEvent::Warning(text) => {
            report.push_warning(text);
        }
    });
    finish_chatgpt_stream(store, report, result, optimize_fts)
}

fn finish_chatgpt_stream(
    store: &Store,
    mut report: ImportReport,
    result: Result<crate::import_chatgpt::ImportReport, crate::import_chatgpt::InterruptedImport>,
    optimize_fts: bool,
) -> StoreResult<ImportReport> {
    let (totals, error) = match result {
        Ok(totals) => (totals, None),
        Err(interrupted) => (interrupted.totals, Some(interrupted.source)),
    };
    report.set_chatgpt_totals(&totals);
    if totals.skipped_existing > 0 {
        report.push_leading_warning(already_stored_warning(totals.skipped_existing));
    }
    if let Some(source) = error {
        if report.conversations_imported == 0 && report.skipped == 0 {
            return Err(source);
        }
        return Err(StoreError::ImportInterrupted {
            source: Box::new(source),
            report: Box::new(report),
        });
    }
    if optimize_fts && !totals.cancelled && totals.imported_messages > 0 {
        optimize_search_index(store);
    }
    Ok(report)
}

/// Size limit for input that starts with `start` and exceeds the general limit.
///
/// Shale's own export of one conversation gets the higher native limit, because
/// everything the exporter writes must be importable. Arrays of exports do not:
/// Shale never writes them, and parsing them needs several times their size.
fn byte_limit_for(start: &[u8], options: &ImportOptions) -> usize {
    let is_shale_json = match options.format_override {
        Some(format) => format == ImportSourceFormat::ShaleJson,
        None => detect_import_format(start).is_ok_and(|f| f == ImportSourceFormat::ShaleJson),
    };
    if is_shale_json && trim_leading_ws(strip_utf8_bom(start)).starts_with(b"{") {
        options.effective_max_shale_json_bytes()
    } else {
        options.effective_max_bytes()
    }
}

/// Reads up to `max_bytes`, continuing to the native limit when the content turns
/// out to be a Shale JSON export.
fn read_input_bounded<R: Read>(
    mut reader: R,
    max_bytes: usize,
    options: &ImportOptions,
) -> StoreResult<Vec<u8>> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() <= max_bytes {
        return Ok(buf);
    }
    let limit = byte_limit_for(&buf, options);
    read_more_bounded(reader, buf, limit)
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> StoreResult<Vec<u8>> {
    read_more_bounded(reader, Vec::new(), max_bytes)
}

/// Appends the rest of `reader` to `buf`, failing once the total exceeds `max_bytes`.
fn read_more_bounded<R: Read>(
    reader: R,
    mut buf: Vec<u8>,
    max_bytes: usize,
) -> StoreResult<Vec<u8>> {
    let remaining = max_bytes.saturating_add(1).saturating_sub(buf.len());
    reader.take(remaining as u64).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(StoreError::Import(format!(
            "input stream exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(buf)
}

/// Compacts the full-text index after an import.
///
/// The imported messages are already saved and searchable, and the next import tries
/// again, so a failure here must not be reported as a failed import.
pub(crate) fn optimize_search_index(store: &Store) {
    if let Err(err) = store.optimize_fts() {
        tracing::warn!(error = %err, "could not optimize the search index after an import");
    }
}

/// Checks one part of a Shale file before it is parsed and returns the weight of its
/// structure, or the reason why it is refused.
pub(crate) fn check_shale_json_limits(json: &[u8]) -> Result<usize, String> {
    // `serde_json` stops one level before `MAX_IMPORT_JSON_DEPTH`.
    check_json_limits(json, &JsonLimits::shale_json(MAX_IMPORT_JSON_DEPTH - 1))
}

/// Returns the reason why a Shale JSON export could not be imported again, if any.
pub(crate) fn shale_json_import_obstacle(json: &str, message_count: usize) -> Option<String> {
    if message_count > MAX_IMPORT_MESSAGES {
        return Some(format!(
            "it has more than the maximum of {MAX_IMPORT_MESSAGES} messages"
        ));
    }
    check_shale_json_limits(json.as_bytes()).err()
}

fn import_directory(
    store: &Store,
    dir: &Path,
    options: &ImportOptions,
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("conversations") && n.ends_with(".json"))
        })
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(StoreError::Import(format!(
            "no conversations*.json files found in {}",
            dir.display()
        )));
    }

    let mut total_bytes: usize = 0;
    let mut shards: Vec<Vec<u8>> = Vec::with_capacity(files.len());
    for file_path in &files {
        let remaining = max_bytes.saturating_sub(total_bytes);
        let (file, _) = open_regular_file_nofollow(file_path, None)?;
        let bytes = read_bounded(file, remaining)?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        let stripped = strip_utf8_bom(&bytes);
        check_json_depth(stripped, max_depth)?;
        shards.push(bytes);
    }

    let first_non_empty = shards
        .iter()
        .find(|s| !trim_leading_ws(strip_utf8_bom(s)).is_empty())
        .ok_or_else(|| StoreError::Import("all files in directory are empty".to_owned()))?;
    let format = match options.format_override {
        Some(f) => f,
        None => detect_import_format(first_non_empty)?,
    };

    ensure_directory_format(format)?;

    let report = store.with_tx(|tx| {
        let mut combined = ImportReport::new(ImportSourceFormat::ChatGpt);
        for shard in &shards {
            let trimmed = strip_utf8_bom(shard);
            if trim_leading_ws(trimmed).is_empty() {
                continue;
            }
            let part = import_chatgpt_in_tx(
                tx,
                trimmed,
                options.skip_existing,
                max_messages,
                combined.messages_imported,
                &mut |warning| combined.push_warning(warning),
            )?;
            combined.conversations_imported += part.imported_conversations;
            combined.messages_imported += part.imported_messages;
            combined.skipped += part.skipped;
        }
        Ok(combined)
    })?;

    if report.messages_imported > 0 && options.optimize_fts {
        optimize_search_index(store);
    }
    Ok(report)
}

fn import_bytes(
    store: &Store,
    raw_bytes: Cow<'_, [u8]>,
    options: &ImportOptions,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    if has_zip_signature(&raw_bytes) {
        let archive = Cursor::new(raw_bytes);
        return import_zip(store, archive, options, &AtomicBool::new(false));
    }
    let bytes = strip_utf8_bom(&raw_bytes);
    if trim_leading_ws(bytes).is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    let format = match options.format_override {
        Some(fmt) => fmt,
        None => match detect_import_format(bytes) {
            Ok(format) => format,
            Err(err) => {
                // A small file is parsed to detect its format, and that fails for deep
                // nesting too. Name the real reason instead of calling it malformed.
                if matches!(trim_leading_ws(bytes).first(), Some(b'{' | b'[')) {
                    check_json_depth(bytes, max_depth)?;
                }
                return Err(err);
            }
        },
    };

    if format == ImportSourceFormat::ShaleJson {
        check_json_limits(bytes, &JsonLimits::shale_json(max_depth)).map_err(StoreError::Import)?;
    } else if format == ImportSourceFormat::ChatGpt {
        // Its importer bounds the values of each conversation.
        check_json_depth(bytes, max_depth)?;
    } else if format != ImportSourceFormat::Markdown {
        check_json_limits(bytes, &JsonLimits::other_apps(max_depth)).map_err(StoreError::Import)?;
    }

    if format == ImportSourceFormat::ChatGpt {
        let report = store.with_tx(|tx| {
            let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
            let part = import_chatgpt_in_tx(
                tx,
                bytes,
                options.skip_existing,
                max_messages,
                0,
                &mut |warning| report.push_warning(warning),
            )?;
            report.conversations_imported = part.imported_conversations;
            report.messages_imported = part.imported_messages;
            report.skipped = part.skipped;
            Ok(report)
        })?;
        if report.messages_imported > 0 && options.optimize_fts {
            optimize_search_index(store);
        }
        return Ok(report);
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|e| StoreError::Import(format!("import input is not valid UTF-8: {e}")))?;

    let mut report = ImportReport::new(format);
    let parsed_conversations = match format {
        ImportSourceFormat::Claude => parse_claude(text, &mut report)?,
        ImportSourceFormat::CherryStudio => parse_cherry_studio(text, &mut report)?,
        ImportSourceFormat::Chatbox => parse_chatbox(text, &mut report)?,
        ImportSourceFormat::OpenWebUi => parse_open_webui(text, &mut report)?,
        ImportSourceFormat::ShaleJson => parse_shale_json(text, &mut report)?,
        ImportSourceFormat::Markdown => {
            parse_markdown(text, options.default_title.as_deref(), &mut report)?
        }
        ImportSourceFormat::Jsonl => {
            parse_jsonl(text, options.default_title.as_deref(), &mut report)?
        }
        ImportSourceFormat::ChatGpt => Vec::new(),
    };
    // The parsed conversations own their text. A file can be 1 GiB, so do not keep it
    // while they are saved.
    drop(raw_bytes);

    persist_parsed_conversations(store, parsed_conversations, options, max_messages, report)
}

/// Whether `dir` directly holds at least one shard of a ChatGPT export.
fn has_chatgpt_shards(dir: &Path) -> StoreResult<bool> {
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name
            .to_str()
            .is_some_and(|n| n.starts_with("conversations") && n.ends_with(".json"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One session of a Chatbox backup.
struct ChatboxSession {
    /// File or folder name, which stands in for a missing session ID.
    name: String,
    layout: SessionLayout,
}

impl ChatboxSession {
    /// Recognizes `sessions/<id>.jsonl` (V3) and `sessions/<path>/session.json` (V2),
    /// possibly inside a wrapping folder.
    fn from_path(path: &str) -> Option<Self> {
        let (folder, file_name) = path.rsplit_once('/')?;
        // Archives made with Finder hold a `._` companion for every file.
        if file_name.starts_with("._") || path.split('/').any(|part| part == "__MACOSX") {
            return None;
        }
        if file_name == "session.json" {
            let start = folder.find("sessions/")?;
            let is_whole_folder_name = start == 0 || folder[..start].ends_with('/');
            return is_whole_folder_name.then(|| Self {
                name: folder[start + "sessions/".len()..].to_owned(),
                layout: SessionLayout::Whole,
            });
        }
        let (stem, extension) = file_name.rsplit_once('.')?;
        (folder.rsplit('/').next() == Some("sessions")
            && extension.eq_ignore_ascii_case("jsonl")
            && !stem.is_empty())
        .then(|| Self {
            name: stem.to_owned(),
            layout: SessionLayout::Rows,
        })
    }
}

/// Finds the session files of an extracted Chatbox backup or of its `sessions` folder.
///
/// Nothing else in the backup is opened, in particular not `settings.json`. Symlinks
/// are ignored because an untrusted archive can point them at unrelated files.
fn chatbox_session_files(dir: &Path) -> StoreResult<Vec<(ChatboxSession, PathBuf)>> {
    /// Folder levels searched below `sessions`.
    const MAX_LEVELS: usize = 4;
    const MAX_FILES: usize = 20_000;

    let is_real_dir = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let nested = dir.join("sessions");
    let sessions_dir = if is_real_dir(&nested) {
        nested
    } else if dir.file_name().is_some_and(|name| name == "sessions") {
        dir.to_path_buf()
    } else {
        return Ok(Vec::new());
    };

    let mut found = Vec::new();
    let mut folders = vec![(sessions_dir, "sessions".to_owned(), 0)];
    while let Some((folder, folder_name, level)) = folders.pop() {
        for entry in std::fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let relative = format!("{folder_name}/{name}");
            if kind.is_dir() && level < MAX_LEVELS {
                folders.push((entry.path(), relative, level + 1));
            } else if kind.is_file()
                && let Some(session) = ChatboxSession::from_path(&relative)
            {
                found.push((session, entry.path()));
            }
            if found.len() + folders.len() > MAX_FILES {
                return Err(StoreError::Import(format!(
                    "the folder has more than the maximum of {MAX_FILES} Chatbox sessions"
                )));
            }
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(found)
}

/// Whether an archive entry may be a whole-export JSON file, as used by V1.
///
/// Files that can hold settings or credentials are excluded by name, so they are
/// never decompressed.
fn is_chatbox_json_candidate(entry_name: &str) -> bool {
    let lower = entry_name.to_ascii_lowercase();
    lower.ends_with(".json")
        && !lower.starts_with("._")
        && !lower.contains('/')
        && !["setting", "config", "credential", "secret", "key", "token"]
            .iter()
            .any(|word| lower.contains(word))
}

/// Imports a Chatbox backup archive without extracting it to disk.
fn import_zip<R: Read + Seek>(
    store: &Store,
    archive: R,
    options: &ImportOptions,
    cancel: &AtomicBool,
) -> StoreResult<ImportReport> {
    let (mut zip, mut entries) = ZipReader::open(archive)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let is_allowed_format = options
        .format_override
        .is_none_or(|format| format == ImportSourceFormat::Chatbox);
    if is_allowed_format {
        let sessions: Vec<_> = entries
            .iter()
            .filter_map(|entry| Some((ChatboxSession::from_path(&entry.name)?, entry)))
            .collect();
        if !sessions.is_empty() {
            return import_chatbox_sessions(
                store,
                sessions,
                |entry, remaining| zip.read_entry(entry, remaining),
                options,
                cancel,
            );
        }

        let mut remaining = options.effective_max_bytes();
        let mut damaged = Vec::new();
        for entry in entries
            .iter()
            .filter(|entry| is_chatbox_json_candidate(&entry.name))
        {
            let bytes = match zip.read_entry(entry, remaining) {
                Ok(bytes) => bytes,
                Err(EntryError::Fatal(err)) => return Err(err),
                Err(EntryError::Damaged { reason, bytes_read }) => {
                    remaining = remaining.saturating_sub(bytes_read);
                    damaged.push(format!("{:?}: {reason}", shortened(&entry.name)));
                    continue;
                }
            };
            remaining -= bytes.len();
            if matches!(
                detect_import_format(&bytes),
                Ok(ImportSourceFormat::Chatbox)
            ) {
                let mut report = import_bytes(
                    store,
                    Cow::Owned(bytes),
                    options,
                    options.effective_max_depth(),
                    options.effective_max_messages(),
                )?;
                for file in damaged {
                    report.push_warning(format!("skipped file {file}"));
                }
                return Ok(report);
            }
        }
        if let Some(file) = damaged.first() {
            return Err(StoreError::Import(format!(
                "cannot read zip archive: file {file}"
            )));
        }
    }
    Err(StoreError::Import(
        "zip archive contains no Chatbox sessions; for other apps, extract the archive and import \
         the JSON, Markdown, or JSONL file"
            .to_owned(),
    ))
}

/// Imports the session files of a Chatbox backup.
///
/// `read` loads one source and must fail when it exceeds the given number of bytes. A
/// source that it reports as damaged is skipped and named.
/// Nothing is saved when `cancel` is set before all files are read.
fn import_chatbox_sessions<S>(
    store: &Store,
    sessions: Vec<(ChatboxSession, S)>,
    mut read: impl FnMut(S, usize) -> Result<Vec<u8>, EntryError>,
    options: &ImportOptions,
    cancel: &AtomicBool,
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::new(ImportSourceFormat::Chatbox);
    if let Some(format) = options.format_override
        && format != ImportSourceFormat::Chatbox
    {
        return Err(StoreError::Import(format!(
            "found Chatbox session files, but the import format is set to {format}"
        )));
    }

    let limits = JsonLimits::other_apps(options.effective_max_depth());
    let mut remaining = options.effective_max_bytes();
    let mut conversations = Vec::new();
    for (session, source) in sessions {
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            return Ok(report);
        }
        // One damaged session must not block the others.
        let bytes = match read(source, remaining) {
            Ok(bytes) => bytes,
            Err(EntryError::Fatal(err)) => return Err(err),
            Err(EntryError::Damaged { reason, bytes_read }) => {
                remaining = remaining.saturating_sub(bytes_read);
                report.skipped += 1;
                report.push_warning(format!(
                    "skipped Chatbox session {:?}: {reason}",
                    shortened(&session.name)
                ));
                continue;
            }
        };
        remaining = remaining.saturating_sub(bytes.len());
        let Ok(text) = std::str::from_utf8(strip_utf8_bom(&bytes)) else {
            report.skipped += 1;
            report.push_warning(format!(
                "skipped Chatbox session {:?}: not valid UTF-8",
                shortened(&session.name)
            ));
            continue;
        };
        conversations.extend(parse_chatbox_session_file(
            &session.name,
            session.layout,
            text,
            &limits,
            &mut report,
        ));
    }
    let max_messages = options.effective_max_messages();
    persist_parsed_conversations(store, conversations, options, max_messages, report)
}

fn persist_parsed_conversations(
    store: &Store,
    parsed_conversations: Vec<ParsedConversation>,
    options: &ImportOptions,
    max_messages: usize,
    mut report: ImportReport,
) -> StoreResult<ImportReport> {
    let format = report.format;
    let mut trees: Vec<(ConversationTree, Vec<String>)> =
        Vec::with_capacity(parsed_conversations.len());
    let mut cumulative_messages: usize = 0;

    for mut parsed in parsed_conversations {
        let mut warnings = std::mem::take(&mut parsed.warnings);
        // Both come from the file, which can hold any length.
        let exported_name = format!(
            "{} (id {})",
            quoted_title(parsed.title.as_deref().unwrap_or("Untitled")),
            shortened(parsed.source_id.as_deref().unwrap_or("unknown"))
        );
        let tree = match materialize_conversation(format, parsed, &exported_name, &mut report) {
            Some(tree) => tree,
            None => {
                report.skipped += 1;
                // Nothing was stored, so the export's own title and ID have to do.
                for warning in warnings {
                    report.push_warning(format!(
                        "skipped {format} conversation {exported_name}: {warning}"
                    ));
                }
                continue;
            }
        };
        cumulative_messages = cumulative_messages.saturating_add(tree.len());
        if cumulative_messages > max_messages {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {max_messages}"
            )));
        }
        warnings.extend(omitted_files_warning(format, &tree));
        trees.push((tree, warnings));
    }

    const IMPORT_TX_BATCH_CONVERSATIONS: usize = 32;
    const IMPORT_TX_BATCH_MESSAGES: usize = 500;

    // Shale exports can add to conversations that already exist, so they are saved all
    // or nothing: a failed import never leaves an existing conversation changed.
    let single_transaction = format == ImportSourceFormat::ShaleJson;
    let mut notes = PersistNotes::default();
    let mut iter = trees.into_iter().peekable();
    while iter.peek().is_some() {
        let mut batch = Vec::new();
        let mut batch_messages = 0usize;
        for (tree, warnings) in iter.by_ref() {
            batch_messages = batch_messages.saturating_add(tree.len());
            batch.push((tree, warnings));
            if !single_transaction
                && (batch.len() >= IMPORT_TX_BATCH_CONVERSATIONS
                    || batch_messages >= IMPORT_TX_BATCH_MESSAGES)
            {
                break;
            }
        }
        store.with_tx(|tx| {
            for (tree, warnings) in batch {
                persist_tree_tx(
                    tx,
                    format,
                    tree,
                    warnings,
                    options.skip_existing,
                    &mut report,
                    &mut notes,
                )?;
            }
            Ok(())
        })?;
    }

    notes.add_to(&mut report);

    if report.messages_imported + report.messages_merged > 0 && options.optimize_fts {
        optimize_search_index(store);
    }

    Ok(report)
}

/// Says how many attachments of a chat from another app arrive without their contents.
/// The ChatGPT and Claude importers have remarks of their own.
fn omitted_files_warning(format: ImportSourceFormat, tree: &ConversationTree) -> Option<String> {
    if !matches!(
        format,
        ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
    ) {
        return None;
    }
    let omitted: usize = tree
        .all_messages()
        .map(|message| message.attachments.len())
        .sum();
    (omitted > 0).then(|| {
        format!("{omitted} file(s) or image(s) imported by name only, without their contents")
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use shale_core::{Conversation, Message};

    use super::*;
    use crate::{MemorySecretStore, export_conversation_json};

    #[test]
    fn failed_index_optimization_does_not_fail_a_saved_import() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch("DROP TRIGGER messages_fts_insert; DROP TABLE messages_fts")?;
                Ok(())
            })
            .unwrap();
        assert!(store.optimize_fts().is_err());
        let report = store
            .import_auto("# T\n\n## User\nhello\n", ImportOptions::default())
            .unwrap();
        assert_eq!(report.messages_imported, 1);
        assert_eq!(store.count_messages().unwrap(), 1);
    }

    #[test]
    fn failed_shale_import_leaves_existing_conversations_unchanged() {
        let store = Store::open_in_memory(Arc::new(MemorySecretStore::new())).unwrap();
        let conversation = |text: &str| {
            let conv = Conversation::new(text);
            let message = Message::user(conv.id, None, text);
            ConversationTree::from_messages(conv, vec![message]).unwrap()
        };
        let mut existing = conversation("stored");
        let import = |json: &str| store.import_auto(json, ImportOptions::default());
        import(&export_conversation_json(&existing).unwrap()).unwrap();
        store
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER fail BEFORE INSERT ON messages WHEN NEW.content = 'fails'
                     BEGIN SELECT RAISE(ABORT, 'disk full'); END",
                )?;
                Ok(())
            })
            .unwrap();

        // The newer export comes first and the failure more than one batch later.
        let id = existing.conversation().id;
        let parent = existing.all_messages().next().map(|m| m.id);
        existing
            .insert_message(Message::user(id, parent, "newer"))
            .unwrap();
        let mut entries = vec![existing];
        entries.extend((0..40).map(|n| conversation(&format!("chat {n}"))));
        entries.push(conversation("fails"));
        let exports: Vec<String> = entries
            .iter()
            .map(|tree| export_conversation_json(tree).unwrap())
            .collect();
        assert!(import(&format!("[{}]", exports.join(","))).is_err());

        assert_eq!(store.count_messages().unwrap(), 1);
        assert_eq!(store.list_conversations().unwrap().len(), 1);
    }

    #[test]
    fn json_limits_count_structure_and_string_bytes_outside_and_inside_strings() {
        let limits = JsonLimits {
            max_depth: 2,
            max_structure: 9,
            max_string_bytes: 6,
            refuse_raw_value_key: true,
        };
        let check = |json: &str| check_json_limits(json.as_bytes(), &limits);
        assert!(check(r#"[["[,[,\""],0]"#).is_ok());
        assert!(check("[[0],0,0]").is_err());
        assert!(check(r#"["1234567"]"#).unwrap_err().contains("6 bytes"));
        assert!(check("[[[[").unwrap_err().contains("depth"));
    }
}
