//! Universal chat history migration and import suite for Shale.
//!
//! Supports automatic format detection and clean-room parsing for user-exported
//! archives from:
//! * **ChatGPT** (`conversations.json` and sharded `conversations-NNN.json` directories)
//! * **Claude** (`conversations.json` with `chat_messages` arrays)
//! * **Cherry Studio** (`indexedDB` backup JSON and flat `topics`/`conversations` exports)
//! * **Chatbox** (V1 JSON, V3 `sessions/*.jsonl` as ZIP or extracted folder, and legacy
//!   `chat-sessions` JSON, with message forks and threads; settings/secrets are never read)
//! * **Open WebUI** (chat exports, preserving branching trees in `chat.history.messages`)
//! * **Shale native JSON** (lossless round-trip of [`crate::export_conversation_json`])
//! * **Markdown** (`# Title` with `## User` / `## Assistant` or `**User:**` / `**Assistant:**` turns)
//! * **JSONL** (per-line `{ role, content, ... }` turns or fine-tuning `{ messages: [...] }` records)
//!
//! All imports enforce strict input byte size, JSON nesting depth, and total
//! message count bounds, validate timestamps and roles, deduplicate existing
//! conversations, and persist atomically inside SQLite WAL transactions with
//! automatic FTS5 full-text indexing.

mod attachments;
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
mod reasoning;
mod shale;
mod types;
mod zip;

use std::fs::File;
use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};

use shale_core::ConversationTree;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::import_chatgpt::import_chatgpt_in_tx;

use chatbox::{parse_chatbox, parse_chatbox_session_file};
use cherry::parse_cherry_studio;
use claude::parse_claude;
use common::{ParsedConversation, check_json_depth, strip_utf8_bom, trim_leading_ws};
use jsonl::parse_jsonl;
use markdown::parse_markdown;
use materialize::materialize_conversation;
use openwebui::parse_open_webui;
use persist::persist_tree_tx;
use shale::parse_shale_json;
use zip::{ZipReader, has_zip_signature};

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
}

/// Auto-detects the export format and imports conversations into `store`.
pub fn import_auto<'a>(
    store: &Store,
    input: impl Into<ImportInput<'a>>,
    mut options: ImportOptions,
) -> StoreResult<ImportReport> {
    let max_bytes = options.effective_max_bytes();
    let max_depth = options.effective_max_depth();
    let max_messages = options.effective_max_messages();

    match input.into() {
        ImportInput::Path(path) => {
            let meta = std::fs::metadata(path)?;
            if meta.is_dir() {
                return import_directory(store, path, &options, max_bytes, max_depth, max_messages);
            }
            let mut file = File::open(path)?;
            let mut signature = Vec::with_capacity(4);
            file.by_ref().take(4).read_to_end(&mut signature)?;
            file.rewind()?;
            let has_zip_extension = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
            if has_zip_extension || has_zip_signature(&signature) {
                // Read from the file directly: only session entries count towards the
                // byte limit, so bundled images do not make an export too large.
                return import_zip(store, file, &options, max_bytes, max_depth, max_messages);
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
            let bytes = read_bounded(file, max_bytes)?;
            import_bytes(store, &bytes, &options, max_bytes, max_depth, max_messages)
        }
        ImportInput::Bytes(bytes) => {
            if bytes.len() > max_bytes {
                return Err(StoreError::Import(format!(
                    "input size ({} bytes) exceeds maximum allowed limit of {max_bytes} bytes",
                    bytes.len()
                )));
            }
            import_bytes(store, bytes, &options, max_bytes, max_depth, max_messages)
        }
        ImportInput::Reader(reader) => {
            let bytes = read_bounded(reader, max_bytes)?;
            import_bytes(store, &bytes, &options, max_bytes, max_depth, max_messages)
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
        let session_files = chatbox_session_paths(dir)?;
        if !session_files.is_empty() {
            return import_chatbox_session_files(
                store,
                session_files.into_iter().map(|path| {
                    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    (stem.to_owned(), path)
                }),
                |path, remaining| read_bounded(File::open(path)?, remaining),
                options,
                max_bytes,
                max_depth,
                max_messages,
            );
        }
        return Err(StoreError::Import(format!(
            "no conversations*.json or sessions/*.jsonl files found in {}",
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

    if format != ImportSourceFormat::ChatGpt {
        return Err(StoreError::Import(format!(
            "directory shard import is only supported for ChatGPT exports (detected {format})"
        )));
    }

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
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    if has_zip_signature(raw_bytes) {
        let archive = Cursor::new(raw_bytes);
        return import_zip(store, archive, options, max_bytes, max_depth, max_messages);
    }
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

    persist_parsed_conversations(store, parsed_conversations, options, max_messages, report)
}

/// Finds V3 Chatbox session files in an extracted export or its `sessions` folder.
///
/// Nothing else in the export is opened, in particular not `settings.json`. Symlinks
/// are ignored because an untrusted archive can point them at unrelated files.
fn chatbox_session_paths(dir: &Path) -> StoreResult<Vec<PathBuf>> {
    let is_real_dir = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let nested = dir.join("sessions");
    let sessions_dir = if is_real_dir(&nested) {
        nested
    } else if dir.file_name().is_some_and(|name| name == "sessions") {
        dir.to_path_buf()
    } else {
        return Ok(Vec::new());
    };
    let mut paths: Vec<PathBuf> = std::fs::read_dir(sessions_dir)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
        })
        .collect();
    paths.sort();
    Ok(paths)
}

/// Returns the session ID when an archive path is `sessions/<id>.jsonl`, possibly
/// inside a wrapping folder.
fn chatbox_session_stem(entry_name: &str) -> Option<&str> {
    let (folder, file_name) = entry_name.rsplit_once('/')?;
    let (stem, extension) = file_name.rsplit_once('.')?;
    (folder.rsplit('/').next() == Some("sessions")
        && extension.eq_ignore_ascii_case("jsonl")
        && !stem.is_empty())
    .then_some(stem)
}

/// Whether an archive entry may be a whole-export JSON file, as used by V1.
///
/// Files that can hold settings or credentials are excluded by name, so they are
/// never decompressed.
fn is_chatbox_json_candidate(entry_name: &str) -> bool {
    let lower = entry_name.to_ascii_lowercase();
    lower.ends_with(".json")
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
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let (mut zip, mut entries) = ZipReader::open(archive)?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));

    let is_allowed_format = options
        .format_override
        .is_none_or(|format| format == ImportSourceFormat::Chatbox);
    if is_allowed_format {
        let sessions: Vec<_> = entries
            .iter()
            .filter_map(|entry| Some((chatbox_session_stem(&entry.name)?.to_owned(), entry)))
            .collect();
        if !sessions.is_empty() {
            return import_chatbox_session_files(
                store,
                sessions.into_iter(),
                |entry, remaining| zip.read_entry(entry, remaining),
                options,
                max_bytes,
                max_depth,
                max_messages,
            );
        }

        let mut remaining = max_bytes;
        for entry in entries
            .iter()
            .filter(|entry| is_chatbox_json_candidate(&entry.name))
        {
            let bytes = zip.read_entry(entry, remaining)?;
            remaining -= bytes.len();
            if matches!(
                detect_import_format(&bytes),
                Ok(ImportSourceFormat::Chatbox)
            ) {
                return import_bytes(store, &bytes, options, max_bytes, max_depth, max_messages);
            }
        }
    }
    Err(StoreError::Import(
        "zip archive contains no Chatbox sessions; for other apps, extract the archive and import \
         the JSON, Markdown, or JSONL file"
            .to_owned(),
    ))
}

/// Imports V3 Chatbox session files, given as `(session ID, source)` pairs.
///
/// `read` loads one source and must fail when it exceeds the given number of bytes.
fn import_chatbox_session_files<S>(
    store: &Store,
    files: impl Iterator<Item = (String, S)>,
    mut read: impl FnMut(S, usize) -> StoreResult<Vec<u8>>,
    options: &ImportOptions,
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let mut report = ImportReport::new(ImportSourceFormat::Chatbox);
    if let Some(format) = options.format_override
        && format != ImportSourceFormat::Chatbox
    {
        return Err(StoreError::Import(format!(
            "found Chatbox session files, but the import format is set to {format}"
        )));
    }

    let mut remaining = max_bytes;
    let mut conversations = Vec::new();
    for (stem, source) in files {
        let bytes = read(source, remaining)?;
        remaining = remaining.saturating_sub(bytes.len());
        let bytes = strip_utf8_bom(&bytes);
        check_json_depth(bytes, max_depth)?;
        // One damaged session must not block the others.
        let Ok(text) = std::str::from_utf8(bytes) else {
            report.skipped += 1;
            report.push_warning(format!("skipped Chatbox session {stem:?}: not valid UTF-8"));
            continue;
        };
        conversations.extend(parse_chatbox_session_file(&stem, text, &mut report));
    }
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
    warn_about_omitted_files(&trees, &mut report);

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

/// Tells the user that attachments of third-party exports arrive without their contents.
fn warn_about_omitted_files(trees: &[ConversationTree], report: &mut ImportReport) {
    if !matches!(
        report.format,
        ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
    ) {
        return;
    }
    let omitted: usize = trees
        .iter()
        .flat_map(ConversationTree::all_messages)
        .map(|message| message.attachments.len())
        .sum();
    if omitted > 0 {
        report.push_warning(format!(
            "{omitted} attachment(s) were imported by name only; their file contents are not included"
        ));
    }
}
