//! Universal chat history migration and import suite for Shale.
//!
//! Supports automatic format detection and clean-room parsing for user-exported
//! archives from:
//! * **ChatGPT** (`conversations.json` and sharded `conversations-NNN.json` directories)
//! * **Claude** (`conversations.json` with `chat_messages` arrays)
//! * **Cherry Studio** (`indexedDB` backup JSON and flat `topics`/`conversations` exports)
//! * **Chatbox** (`chat-sessions` JSON exports; settings/secrets are never read)
//! * **Open WebUI** (chat exports, preserving branching trees in `chat.history.messages`)
//! * **Shale native JSON** (lossless round-trip of [`crate::export_conversation_json`])
//! * **Markdown** (`# Title` with `## User` / `## Assistant` or `**User:**` / `**Assistant:**` turns)
//! * **JSONL** (per-line `{ role, content, ... }` turns or fine-tuning `{ messages: [...] }` records)
//!
//! All imports enforce strict input byte size, JSON nesting depth, and total
//! message count bounds, validate timestamps and roles, deduplicate existing
//! conversations, and persist atomically inside SQLite WAL transactions with
//! automatic FTS5 full-text indexing.
//!
//! ChatGPT files and directories are the exception: they routinely exceed the
//! byte bound, so they are delegated to the streaming importer in
//! [`crate::import_chatgpt`], which bounds and commits each conversation
//! separately instead of buffering the whole archive.

mod chatbox;
mod cherry;
mod claude;
mod common;
mod detect;
mod jsonl;
mod markdown;
mod materialize;
mod openwebui;
mod persist;
mod shale;
mod types;

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use shale_core::ConversationTree;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::import_chatgpt::{
    StreamEvent, collect_input_files, import_chatgpt_in_tx, skip_bom_and_whitespace,
    stream_export_files,
};

use chatbox::parse_chatbox;
use cherry::parse_cherry_studio;
use claude::parse_claude;
use common::{check_json_depth, strip_utf8_bom, trim_leading_ws};
use jsonl::parse_jsonl;
use markdown::parse_markdown;
use materialize::materialize_conversation;
use openwebui::parse_open_webui;
use persist::persist_tree_tx;
use shale::parse_shale_json;

pub use detect::detect_import_format;
pub use types::{
    FORMAT_SNIFF_PREFIX_BYTES, ImportInput, ImportOptions, ImportReport, ImportSourceFormat,
    MAX_IMPORT_BYTES, MAX_IMPORT_JSON_DEPTH, MAX_IMPORT_MESSAGES,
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
    /// report progress every few conversations, and once more before returning an
    /// error so the caller knows how much was kept. When cancelled they
    /// return `Ok` with [`ImportReport::cancelled`] set, and every conversation
    /// committed so far is kept. Other formats are parsed as a whole: `cancel`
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
            if bytes.len() > max_bytes {
                return Err(StoreError::Import(format!(
                    "input size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
                    bytes.len()
                )));
            }
            import_bytes(store, bytes, &options, max_depth, max_messages)
        }
        ImportInput::Reader(reader) => {
            let bytes = read_bounded(reader, max_bytes)?;
            import_bytes(store, &bytes, &options, max_depth, max_messages)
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
    mut options: ImportOptions,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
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
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        return Err(StoreError::Import(
            "zip archives are not read directly; extract the archive and import the JSON, \
             Markdown, or JSONL file"
                .to_owned(),
        ));
    }
    // The size limit protects the whole-file parsers below, so classify the file
    // first and let ChatGPT exports of any size take the streaming importer.
    if meta.is_file() && options.allows_chatgpt_streaming() {
        let format = match options.format_override {
            Some(format) => format,
            None => sniff_file_format(path)?
                .ok_or_else(|| StoreError::Import("import input is empty".to_owned()))?,
        };
        if format == ImportSourceFormat::ChatGpt {
            let files = [path.to_path_buf()];
            return stream_chatgpt_files(store, &files, options.optimize_fts, cancel, progress);
        }
        if cancel.load(Ordering::Acquire) {
            let mut report = ImportReport::new(format);
            report.cancelled = true;
            return Ok(report);
        }
        options.format_override = Some(format);
    }

    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if meta.len() > max_bytes_u64 {
        return Err(StoreError::Import(format!(
            "input file size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
            meta.len()
        )));
    }
    if options.default_title.is_none()
        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
    {
        let trimmed = stem.trim();
        if !trimmed.is_empty() {
            options.default_title = Some(trimmed.to_owned());
        }
    }
    let file = File::open(path)?;
    let bytes = read_bounded(file, max_bytes)?;
    import_bytes(store, &bytes, &options, max_depth, max_messages)
}

/// Detects the format of `path` from a bounded prefix, or returns `None` when the
/// file holds nothing but whitespace.
fn sniff_file_format(path: &Path) -> StoreResult<Option<ImportSourceFormat>> {
    let mut reader = BufReader::new(File::open(path)?);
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

/// Runs the streaming ChatGPT importer and translates its totals and skip
/// reasons into the universal [`ImportReport`].
fn stream_chatgpt_files(
    store: &Store,
    files: &[PathBuf],
    optimize_fts: bool,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
    let totals = stream_export_files(
        store,
        files,
        cancel,
        optimize_fts,
        &mut |event| match event {
            StreamEvent::Progress(totals) => {
                report.set_chatgpt_totals(totals);
                progress(&report);
            }
            StreamEvent::SkippedInvalid(reason) => report.push_warning(reason),
        },
    )?;
    report.set_chatgpt_totals(&totals);
    Ok(report)
}

fn read_bounded<R: Read>(reader: R, max_bytes: usize) -> StoreResult<Vec<u8>> {
    let cap_plus_one = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(cap_plus_one);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(StoreError::Import(format!(
            "input stream exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(buf)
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
        let bytes = read_bounded(File::open(file_path)?, remaining)?;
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
            )?;
            combined.conversations_imported += part.imported_conversations;
            combined.messages_imported += part.imported_messages;
            combined.skipped += part.skipped;
            for w in part.warnings {
                combined.push_warning(w);
            }
        }
        Ok(combined)
    })?;

    if report.messages_imported > 0 && options.optimize_fts {
        store.optimize_fts()?;
    }
    Ok(report)
}

fn import_bytes(
    store: &Store,
    raw_bytes: &[u8],
    options: &ImportOptions,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let bytes = strip_utf8_bom(raw_bytes);
    if trim_leading_ws(bytes).is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    let format = match options.format_override {
        Some(fmt) => fmt,
        None => detect_import_format(bytes)?,
    };

    if matches!(
        format,
        ImportSourceFormat::ChatGpt
            | ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson
            | ImportSourceFormat::Jsonl
    ) {
        check_json_depth(bytes, max_depth)?;
    }

    if format == ImportSourceFormat::ChatGpt {
        let report = store.with_tx(|tx| {
            let part = import_chatgpt_in_tx(tx, bytes, options.skip_existing, max_messages, 0)?;
            let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
            report.conversations_imported = part.imported_conversations;
            report.messages_imported = part.imported_messages;
            report.skipped = part.skipped;
            for w in part.warnings {
                report.push_warning(w);
            }
            Ok(report)
        })?;
        if report.messages_imported > 0 && options.optimize_fts {
            store.optimize_fts()?;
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

    let mut trees: Vec<ConversationTree> = Vec::with_capacity(parsed_conversations.len());
    let mut cumulative_messages: usize = 0;

    for parsed in parsed_conversations {
        let tree = match materialize_conversation(format, parsed, &mut report) {
            Some(tree) => tree,
            None => {
                report.skipped += 1;
                continue;
            }
        };
        cumulative_messages = cumulative_messages.saturating_add(tree.len());
        if cumulative_messages > max_messages {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {max_messages}"
            )));
        }
        trees.push(tree);
    }

    const IMPORT_TX_BATCH_CONVERSATIONS: usize = 32;
    const IMPORT_TX_BATCH_MESSAGES: usize = 500;

    let mut iter = trees.into_iter().peekable();
    while iter.peek().is_some() {
        let mut batch = Vec::new();
        let mut batch_messages = 0usize;
        for tree in iter.by_ref() {
            batch_messages = batch_messages.saturating_add(tree.len());
            batch.push(tree);
            if batch.len() >= IMPORT_TX_BATCH_CONVERSATIONS
                || batch_messages >= IMPORT_TX_BATCH_MESSAGES
            {
                break;
            }
        }
        store.with_tx(|tx| {
            for tree in batch {
                persist_tree_tx(tx, format, tree, options.skip_existing, &mut report)?;
            }
            Ok(())
        })?;
    }

    if report.messages_imported > 0 && options.optimize_fts {
        store.optimize_fts()?;
    }

    Ok(report)
}
