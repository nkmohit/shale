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

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::OptionalExtension;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, ConversationTree,
    Message, MessageId, MessageStatus, ProviderKind, Role,
};
use uuid::Uuid;

use crate::db::Store;
use crate::error::{StoreError, StoreResult};
use crate::export::{
    EXPORT_FORMAT, JsonExportOwned, MARKDOWN_EXPORT_MARKER, MARKDOWN_META_END, MARKDOWN_META_START,
    validate_export_header,
};
use crate::import_chatgpt::{import_chatgpt_in_tx, import_chatgpt_reader_in_tx};
use crate::repo::{conversation_exists_tx, insert_conversation_tx, insert_message_tx};

/// Hard upper bound on total input bytes read during a single import (128 MiB).
pub const MAX_IMPORT_BYTES: usize = 128 * 1024 * 1024;

/// Hard upper bound on total messages imported in a single import run (200,000).
pub const MAX_IMPORT_MESSAGES: usize = 200_000;

/// Hard upper bound on JSON nesting depth checked before deserialization.
pub const MAX_IMPORT_JSON_DEPTH: usize = 128;

/// Maximum prefix size inspected by [`detect_import_format`] (256 KiB).
pub const FORMAT_SNIFF_PREFIX_BYTES: usize = 256 * 1024;

/// Maximum diagnostic warning strings stored in a single [`ImportReport`].
const MAX_REPORT_WARNINGS: usize = 256;

/// Supported source formats for universal chat history migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportSourceFormat {
    /// OpenAI ChatGPT `conversations.json` export.
    ChatGpt,
    /// Anthropic Claude `conversations.json` export.
    Claude,
    /// Cherry Studio IndexedDB backup or flat topics/conversations export.
    CherryStudio,
    /// Chatbox `chat-sessions` JSON export.
    Chatbox,
    /// Open WebUI JSON export (with optional branching `chat.history.messages`).
    OpenWebUi,
    /// Shale native JSON export produced by [`crate::export_conversation_json`].
    ShaleJson,
    /// Structured Markdown chat transcript (`# Title`, `## User`, `**Assistant:**`, etc.).
    Markdown,
    /// Line-delimited JSON turns or fine-tuning `{ "messages": [...] }` records.
    Jsonl,
}

impl ImportSourceFormat {
    /// Human-readable display label for UI and logs.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ChatGpt => "ChatGPT",
            Self::Claude => "Claude",
            Self::CherryStudio => "Cherry Studio",
            Self::Chatbox => "Chatbox",
            Self::OpenWebUi => "Open WebUI",
            Self::ShaleJson => "Shale JSON",
            Self::Markdown => "Markdown",
            Self::Jsonl => "JSONL",
        }
    }
}

impl fmt::Display for ImportSourceFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Configuration options for [`Store::import_auto`] and [`import_auto`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOptions {
    /// Explicit format override; when `None`, [`detect_import_format`] is used.
    pub format_override: Option<ImportSourceFormat>,
    /// When `true` (default), conversations whose deterministic ID already exists
    /// in the store are skipped rather than duplicated.
    pub skip_existing: bool,
    /// Optional fallback title for single-conversation formats (Markdown, raw JSONL)
    /// when the content itself carries no title.
    pub default_title: Option<String>,
    /// Maximum input bytes accepted; always clamped to [`MAX_IMPORT_BYTES`].
    pub max_bytes: usize,
    /// Maximum JSON nesting depth accepted; always clamped to [`MAX_IMPORT_JSON_DEPTH`].
    pub max_json_depth: usize,
    /// Maximum total messages accepted; always clamped to [`MAX_IMPORT_MESSAGES`].
    pub max_messages: usize,
    /// Whether to run FTS5 index optimization after importing messages (default: `true`).
    pub optimize_fts: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            format_override: None,
            skip_existing: true,
            default_title: None,
            max_bytes: MAX_IMPORT_BYTES,
            max_json_depth: MAX_IMPORT_JSON_DEPTH,
            max_messages: MAX_IMPORT_MESSAGES,
            optimize_fts: true,
        }
    }
}

impl ImportOptions {
    fn effective_max_bytes(&self) -> usize {
        self.max_bytes.min(MAX_IMPORT_BYTES)
    }

    fn effective_max_depth(&self) -> usize {
        self.max_json_depth.min(MAX_IMPORT_JSON_DEPTH)
    }

    fn effective_max_messages(&self) -> usize {
        self.max_messages.min(MAX_IMPORT_MESSAGES)
    }
}

/// Rich outcome summary returned by [`Store::import_auto`] and [`import_auto`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// Detected or overridden source format.
    pub format: ImportSourceFormat,
    /// Number of conversations newly persisted.
    pub conversations_imported: u64,
    /// Number of messages newly persisted across all imported conversations.
    pub messages_imported: u64,
    /// Number of conversations or records skipped (existing duplicates, empty, or malformed).
    pub skipped: u64,
    /// Non-fatal warnings recorded while parsing or normalizing the archive.
    pub warnings: Vec<String>,
}

impl ImportReport {
    fn new(format: ImportSourceFormat) -> Self {
        Self {
            format,
            conversations_imported: 0,
            messages_imported: 0,
            skipped: 0,
            warnings: Vec::new(),
        }
    }

    fn push_warning(&mut self, msg: impl Into<String>) {
        if self.warnings.len() < MAX_REPORT_WARNINGS {
            self.warnings.push(msg.into());
        } else if self.warnings.len() == MAX_REPORT_WARNINGS {
            self.warnings
                .push("additional warnings omitted (limit reached)".to_owned());
        }
    }

    /// Human-readable one-line summary of the import run.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "Imported {} conversation{} ({} message{}) from {}, skipped {}",
            self.conversations_imported,
            if self.conversations_imported == 1 {
                ""
            } else {
                "s"
            },
            self.messages_imported,
            if self.messages_imported == 1 { "" } else { "s" },
            self.format,
            self.skipped
        )
    }
}

/// Flexible input source accepted by [`Store::import_auto`] and [`import_auto`].
pub enum ImportInput<'a> {
    /// A filesystem path to an export file (or a directory of sharded ChatGPT JSON files).
    Path(&'a Path),
    /// An in-memory byte slice.
    Bytes(&'a [u8]),
    /// Any streaming reader.
    Reader(Box<dyn Read + 'a>),
}

impl<'a> ImportInput<'a> {
    /// Creates an input referencing a filesystem path.
    #[must_use]
    pub fn path(path: &'a Path) -> Self {
        Self::Path(path)
    }

    /// Creates an input referencing an in-memory byte slice.
    #[must_use]
    pub fn bytes(bytes: &'a [u8]) -> Self {
        Self::Bytes(bytes)
    }

    /// Creates an input wrapping any [`Read`] implementation.
    #[must_use]
    pub fn reader<R: Read + 'a>(reader: R) -> Self {
        Self::Reader(Box::new(reader))
    }
}

impl<'a> From<&'a Path> for ImportInput<'a> {
    fn from(path: &'a Path) -> Self {
        Self::Path(path)
    }
}

impl<'a> From<&'a PathBuf> for ImportInput<'a> {
    fn from(path: &'a PathBuf) -> Self {
        Self::Path(path.as_path())
    }
}

impl<'a> From<&'a [u8]> for ImportInput<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::Bytes(bytes)
    }
}

impl<'a> From<&'a Vec<u8>> for ImportInput<'a> {
    fn from(bytes: &'a Vec<u8>) -> Self {
        Self::Bytes(bytes.as_slice())
    }
}

impl<'a> From<&'a str> for ImportInput<'a> {
    fn from(text: &'a str) -> Self {
        Self::Bytes(text.as_bytes())
    }
}

impl<'a> From<&'a String> for ImportInput<'a> {
    fn from(text: &'a String) -> Self {
        Self::Bytes(text.as_bytes())
    }
}

impl From<File> for ImportInput<'_> {
    fn from(file: File) -> Self {
        Self::Reader(Box::new(file))
    }
}

impl<'a, T: AsRef<[u8]> + 'a> From<Cursor<T>> for ImportInput<'a> {
    fn from(cursor: Cursor<T>) -> Self {
        Self::Reader(Box::new(cursor))
    }
}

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
            import_stream(store, file, &options, max_bytes, max_depth, max_messages)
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
            import_stream(store, reader, &options, max_bytes, max_depth, max_messages)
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

fn read_prefix_up_to<R: Read>(reader: &mut R, limit: usize) -> StoreResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(limit.min(64 * 1024));
    let mut limited = reader.take(limit as u64);
    limited.read_to_end(&mut buf)?;
    Ok(buf)
}

fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (0xC2..=0xDF).contains(&first) {
        2
    } else if (0xE0..=0xEF).contains(&first) {
        3
    } else if (0xF0..=0xF4).contains(&first) {
        4
    } else {
        1
    }
}

/// Streaming [`Read`] adapter that incrementally enforces byte-size limits,
/// UTF-8 validity, and JSON container nesting depth without buffering the full
/// export in RAM.
struct BoundedJsonReader<R> {
    inner: R,
    bytes_read: usize,
    max_bytes: usize,
    max_depth: Option<usize>,
    in_string: bool,
    escaped: bool,
    depth: usize,
    validate_utf8: bool,
    utf8_pending: [u8; 4],
    utf8_pending_len: usize,
    error: Option<StoreError>,
}

impl<R> BoundedJsonReader<R> {
    fn new(
        inner: R,
        initial_bytes_read: usize,
        max_bytes: usize,
        max_depth: Option<usize>,
        validate_utf8: bool,
    ) -> Self {
        Self {
            inner,
            bytes_read: initial_bytes_read,
            max_bytes,
            max_depth,
            in_string: false,
            escaped: false,
            depth: 0,
            validate_utf8,
            utf8_pending: [0; 4],
            utf8_pending_len: 0,
            error: None,
        }
    }

    fn take_error(&mut self) -> Option<StoreError> {
        self.error.take()
    }

    fn check_utf8_chunk(&mut self, chunk: &[u8]) -> Result<(), ()> {
        let mut offset = 0usize;
        if self.utf8_pending_len > 0 {
            let expected = utf8_char_width(self.utf8_pending[0]);
            let needed = expected.saturating_sub(self.utf8_pending_len);
            let take = needed.min(chunk.len());
            self.utf8_pending[self.utf8_pending_len..self.utf8_pending_len + take]
                .copy_from_slice(&chunk[..take]);
            self.utf8_pending_len += take;
            offset = take;

            if take < needed {
                if let Err(e) = std::str::from_utf8(&self.utf8_pending[..self.utf8_pending_len])
                    && e.error_len().is_some()
                {
                    self.error = Some(StoreError::Import(format!(
                        "import input is not valid UTF-8: {e}"
                    )));
                    return Err(());
                }
                return Ok(());
            }

            if let Err(e) = std::str::from_utf8(&self.utf8_pending[..self.utf8_pending_len]) {
                self.error = Some(StoreError::Import(format!(
                    "import input is not valid UTF-8: {e}"
                )));
                return Err(());
            }
            self.utf8_pending_len = 0;
        }

        let rest = &chunk[offset..];
        if let Err(e) = std::str::from_utf8(rest) {
            if e.error_len().is_none() {
                let rem = &rest[e.valid_up_to()..];
                self.utf8_pending[..rem.len()].copy_from_slice(rem);
                self.utf8_pending_len = rem.len();
            } else {
                self.error = Some(StoreError::Import(format!(
                    "import input is not valid UTF-8: {e}"
                )));
                return Err(());
            }
        }
        Ok(())
    }

    fn check_depth_chunk(&mut self, chunk: &[u8], max_depth: usize) -> Result<(), ()> {
        for &b in chunk {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match b {
                b'"' => self.in_string = true,
                b'{' | b'[' => {
                    self.depth = self.depth.saturating_add(1);
                    if self.depth > max_depth {
                        self.error = Some(StoreError::Import(format!(
                            "JSON nesting depth exceeds maximum allowed limit of {max_depth}"
                        )));
                        return Err(());
                    }
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for BoundedJsonReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.error.is_some() {
            return Err(std::io::Error::other("import stream aborted"));
        }
        let n = self.inner.read(buf)?;
        if n == 0 {
            if self.validate_utf8 && self.utf8_pending_len > 0 {
                self.error = Some(StoreError::Import(
                    "import input is not valid UTF-8: unexpected end of input".to_owned(),
                ));
                return Err(std::io::Error::other("invalid utf-8"));
            }
            return Ok(0);
        }

        self.bytes_read = self.bytes_read.saturating_add(n);
        if self.bytes_read > self.max_bytes {
            self.error = Some(StoreError::Import(format!(
                "input stream exceeds maximum allowed limit of {} bytes",
                self.max_bytes
            )));
            return Err(std::io::Error::other("max bytes exceeded"));
        }

        let chunk = &buf[..n];
        if self.validate_utf8 && self.check_utf8_chunk(chunk).is_err() {
            return Err(std::io::Error::other("invalid utf-8"));
        }
        if let Some(max_depth) = self.max_depth
            && self.check_depth_chunk(chunk, max_depth).is_err()
        {
            return Err(std::io::Error::other("max json depth exceeded"));
        }
        Ok(n)
    }
}

/// Bounded transaction batcher for streaming imports with full rollback on error.
///
/// Conversations are materialized one-by-one and committed in bounded SQLite
/// transactions so peak memory stays nearly constant while concurrent WAL
/// readers and UI writes are never starved. If an error occurs mid-stream
/// (such as exceeding `max_messages` or hitting truncated JSON), any already
/// committed conversations from this import run are cleanly removed.
const IMPORT_TX_BATCH_CONVERSATIONS: usize = 64;
const IMPORT_TX_BATCH_MESSAGES: usize = 500;

struct BatchPersister<'a> {
    store: &'a Store,
    format: ImportSourceFormat,
    skip_existing: bool,
    max_messages: usize,
    cumulative_messages: usize,
    pending: Vec<ConversationTree>,
    pending_messages: usize,
    committed_ids: Vec<ConversationId>,
    report: ImportReport,
}

impl<'a> BatchPersister<'a> {
    fn new(
        store: &'a Store,
        format: ImportSourceFormat,
        skip_existing: bool,
        max_messages: usize,
    ) -> Self {
        Self {
            store,
            format,
            skip_existing,
            max_messages,
            cumulative_messages: 0,
            pending: Vec::with_capacity(IMPORT_TX_BATCH_CONVERSATIONS),
            pending_messages: 0,
            committed_ids: Vec::new(),
            report: ImportReport::new(format),
        }
    }

    fn record_skipped(&mut self, warning: Option<String>) {
        self.report.skipped += 1;
        if let Some(msg) = warning {
            self.report.push_warning(msg);
        }
    }

    fn push_warning(&mut self, msg: impl Into<String>) {
        self.report.push_warning(msg);
    }

    fn push_parsed(&mut self, parsed: ParsedConversation) -> StoreResult<()> {
        let Some(tree) = materialize_conversation(self.format, parsed, &mut self.report) else {
            self.report.skipped += 1;
            return Ok(());
        };
        self.cumulative_messages = self.cumulative_messages.saturating_add(tree.len());
        if self.cumulative_messages > self.max_messages {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {}",
                self.max_messages
            )));
        }
        self.pending_messages = self.pending_messages.saturating_add(tree.len());
        self.pending.push(tree);
        if self.pending.len() >= IMPORT_TX_BATCH_CONVERSATIONS
            || self.pending_messages >= IMPORT_TX_BATCH_MESSAGES
        {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> StoreResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        self.pending_messages = 0;
        let mut inserted = Vec::with_capacity(batch.len());
        let format = self.format;
        let skip_existing = self.skip_existing;
        let report = &mut self.report;
        self.store.with_tx(|tx| {
            for tree in batch {
                if let Some(conv_id) = persist_tree_tx(tx, format, tree, skip_existing, report)? {
                    inserted.push(conv_id);
                }
            }
            Ok(())
        })?;
        self.committed_ids.extend(inserted);
        Ok(())
    }

    fn rollback(&mut self) {
        self.pending.clear();
        self.pending_messages = 0;
        if self.committed_ids.is_empty() {
            return;
        }
        let ids = std::mem::take(&mut self.committed_ids);
        for chunk in ids.chunks(IMPORT_TX_BATCH_CONVERSATIONS) {
            let _ = self.store.with_tx(|tx| {
                let mut stmt = tx.prepare_cached("DELETE FROM conversations WHERE id = ?1")?;
                for conv_id in chunk {
                    stmt.execute([conv_id.to_string()])?;
                }
                Ok(())
            });
        }
    }

    fn finish(mut self, optimize_fts: bool) -> StoreResult<ImportReport> {
        if let Err(err) = self.flush_batch() {
            self.rollback();
            return Err(err);
        }
        if self.report.messages_imported > 0 && optimize_fts {
            self.store.optimize_fts()?;
        }
        Ok(self.report)
    }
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

fn import_stream<R: Read>(
    store: &Store,
    mut reader: R,
    options: &ImportOptions,
    max_bytes: usize,
    max_depth: usize,
    max_messages: usize,
) -> StoreResult<ImportReport> {
    let sniff_cap = FORMAT_SNIFF_PREFIX_BYTES
        .saturating_add(4)
        .min(max_bytes.saturating_add(1));
    let mut prefix = read_prefix_up_to(&mut reader, sniff_cap)?;
    if prefix.len() > max_bytes {
        return Err(StoreError::Import(format!(
            "input stream exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }

    let mut has_more = prefix.len() == sniff_cap;
    let bom_len = if prefix.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    let mut skipped_bytes = bom_len;
    if bom_len > 0 {
        prefix.drain(..bom_len);
    }

    // If the entire initial sniff window was ASCII whitespace, advance until
    // we find non-whitespace or hit EOF / `max_bytes`.
    while trim_leading_ws(&prefix).is_empty() {
        if !has_more {
            return Err(StoreError::Import("import input is empty".to_owned()));
        }
        skipped_bytes = skipped_bytes.saturating_add(prefix.len());
        let remaining = max_bytes.saturating_sub(skipped_bytes);
        let next_cap = FORMAT_SNIFF_PREFIX_BYTES
            .saturating_add(4)
            .min(remaining.saturating_add(1));
        prefix = read_prefix_up_to(&mut reader, next_cap)?;
        if skipped_bytes.saturating_add(prefix.len()) > max_bytes {
            return Err(StoreError::Import(format!(
                "input stream exceeds maximum allowed limit of {max_bytes} bytes"
            )));
        }
        has_more = prefix.len() == next_cap;
    }

    let format = match options.format_override {
        Some(fmt) => fmt,
        None => detect_import_format_inner(&prefix, has_more)?,
    };

    let depth_limit = if matches!(
        format,
        ImportSourceFormat::ChatGpt
            | ImportSourceFormat::Claude
            | ImportSourceFormat::CherryStudio
            | ImportSourceFormat::Chatbox
            | ImportSourceFormat::OpenWebUi
            | ImportSourceFormat::ShaleJson
            | ImportSourceFormat::Jsonl
    ) {
        Some(max_depth)
    } else {
        None
    };

    let first_non_ws = trim_leading_ws(&prefix).first().copied();
    let chained = Cursor::new(prefix).chain(reader);
    let mut guarded = BoundedJsonReader::new(
        chained,
        skipped_bytes,
        max_bytes,
        depth_limit,
        format != ImportSourceFormat::ChatGpt,
    );

    if format == ImportSourceFormat::ChatGpt {
        let is_single_object = first_non_ws == Some(b'{');
        let result = store.with_tx(|tx| {
            let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
            let part = import_chatgpt_reader_in_tx(
                tx,
                buf_reader,
                is_single_object,
                options.skip_existing,
                max_messages,
                0,
            )?;
            let mut report = ImportReport::new(ImportSourceFormat::ChatGpt);
            report.conversations_imported = part.imported_conversations;
            report.messages_imported = part.imported_messages;
            report.skipped = part.skipped;
            for w in part.warnings {
                report.push_warning(w);
            }
            Ok(report)
        });
        let report = match result {
            Ok(report) => report,
            Err(err) => {
                if let Some(guard_err) = guarded.take_error() {
                    return Err(guard_err);
                }
                return Err(err);
            }
        };
        if report.messages_imported > 0 && options.optimize_fts {
            store.optimize_fts()?;
        }
        return Ok(report);
    }

    let mut persister = BatchPersister::new(store, format, options.skip_existing, max_messages);

    let parse_result = match format {
        ImportSourceFormat::Claude
        | ImportSourceFormat::CherryStudio
        | ImportSourceFormat::Chatbox
        | ImportSourceFormat::OpenWebUi
        | ImportSourceFormat::ShaleJson => {
            let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
            let mut de = serde_json::Deserializer::from_reader(buf_reader);
            stream_json_format(format, &mut de, &mut persister)
        }
        ImportSourceFormat::Jsonl => {
            let buf_reader = BufReader::with_capacity(64 * 1024, &mut guarded);
            stream_jsonl(buf_reader, options.default_title.as_deref(), &mut persister)
        }
        ImportSourceFormat::Markdown => {
            let mut full = Vec::new();
            match guarded.read_to_end(&mut full) {
                Ok(_) => match std::str::from_utf8(&full) {
                    Ok(text) => {
                        match parse_markdown(
                            text,
                            options.default_title.as_deref(),
                            &mut persister.report,
                        ) {
                            Ok(convs) => {
                                let mut res = Ok(());
                                for conv in convs {
                                    if let Err(e) = persister.push_parsed(conv) {
                                        res = Err(e);
                                        break;
                                    }
                                }
                                res
                            }
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(StoreError::Import(format!(
                        "import input is not valid UTF-8: {e}"
                    ))),
                },
                Err(io_err) => Err(StoreError::Io(io_err)),
            }
        }
        ImportSourceFormat::ChatGpt => unreachable!(),
    };

    if let Err(err) = parse_result {
        persister.rollback();
        if let Some(guard_err) = guarded.take_error() {
            return Err(guard_err);
        }
        return Err(err);
    }
    if let Some(guard_err) = guarded.take_error() {
        persister.rollback();
        return Err(guard_err);
    }

    persister.finish(options.optimize_fts)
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

    let mut persister = BatchPersister::new(store, format, options.skip_existing, max_messages);

    let parse_result = match format {
        ImportSourceFormat::Claude
        | ImportSourceFormat::CherryStudio
        | ImportSourceFormat::Chatbox
        | ImportSourceFormat::OpenWebUi
        | ImportSourceFormat::ShaleJson => {
            let mut de = serde_json::Deserializer::from_slice(bytes);
            stream_json_format(format, &mut de, &mut persister)
        }
        ImportSourceFormat::Markdown => {
            match parse_markdown(
                text,
                options.default_title.as_deref(),
                &mut persister.report,
            ) {
                Ok(convs) => {
                    let mut res = Ok(());
                    for conv in convs {
                        if let Err(e) = persister.push_parsed(conv) {
                            res = Err(e);
                            break;
                        }
                    }
                    res
                }
                Err(e) => Err(e),
            }
        }
        ImportSourceFormat::Jsonl => stream_jsonl(
            Cursor::new(bytes),
            options.default_title.as_deref(),
            &mut persister,
        ),
        ImportSourceFormat::ChatGpt => unreachable!(),
    };

    if let Err(err) = parse_result {
        persister.rollback();
        return Err(err);
    }

    persister.finish(options.optimize_fts)
}

// ---------------------------------------------------------------------------
// Format detection (bounded prefix scan)
// ---------------------------------------------------------------------------

/// Pure heuristic format sniffer over UTF-8 JSON, Markdown, and JSONL exports.
///
/// Inspects at most [`FORMAT_SNIFF_PREFIX_BYTES`] bytes so large exports can be
/// classified without allocating or parsing the entire archive.
pub fn detect_import_format(bytes: &[u8]) -> StoreResult<ImportSourceFormat> {
    detect_import_format_inner(bytes, false)
}

fn detect_import_format_inner(
    bytes: &[u8],
    has_more_bytes: bool,
) -> StoreResult<ImportSourceFormat> {
    let bytes = strip_utf8_bom(bytes);
    let trimmed = trim_leading_ws(bytes);
    if trimmed.is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    let prefix_len = trimmed.len().min(FORMAT_SNIFF_PREFIX_BYTES);
    let prefix_bytes = &trimmed[..prefix_len];
    let truncated = has_more_bytes || prefix_len < trimmed.len();
    let prefix = decode_utf8_prefix(prefix_bytes, truncated)?;
    let is_complete = !truncated;

    match trimmed.first().copied() {
        Some(b'{') => detect_object_or_jsonl(prefix, is_complete),
        Some(b'[') => detect_array(prefix, is_complete),
        Some(_) => detect_markdown(prefix),
        None => Err(StoreError::Import("import input is empty".to_owned())),
    }
}

fn decode_utf8_prefix(slice: &[u8], truncated_at_limit: bool) -> StoreResult<&str> {
    match std::str::from_utf8(slice) {
        Ok(s) => Ok(s),
        Err(err) => {
            if truncated_at_limit && err.error_len().is_none() {
                // Prefix cut through the middle of a trailing multi-byte UTF-8 sequence.
                let valid = &slice[..err.valid_up_to()];
                std::str::from_utf8(valid)
                    .map_err(|e| StoreError::Import(format!("input is not valid UTF-8: {e}")))
            } else {
                Err(StoreError::Import(format!(
                    "input is not valid UTF-8 at byte {}",
                    err.valid_up_to()
                )))
            }
        }
    }
}

fn detect_object_or_jsonl(prefix: &str, is_complete: bool) -> StoreResult<ImportSourceFormat> {
    // Check for multi-line JSONL first: line 1 is a JSON object and either
    // another line parses as a JSON object or line 1 itself is a JSONL record
    // followed by another `{...` line.
    let mut non_empty_lines = prefix.lines().map(str::trim).filter(|l| !l.is_empty());
    if let Some(first_line) = non_empty_lines.next()
        && let Ok(Value::Object(first_obj)) = serde_json::from_str::<Value>(first_line)
    {
        let rest: Vec<&str> = non_empty_lines.take(32).collect();
        if !rest.is_empty() {
            let has_other_json_object = rest
                .iter()
                .any(|line| matches!(serde_json::from_str::<Value>(line), Ok(Value::Object(_))));
            if has_other_json_object {
                return Ok(ImportSourceFormat::Jsonl);
            }
            let first_is_jsonl_record = matches!(
                classify_single_object(&first_obj),
                Ok(ImportSourceFormat::Jsonl)
            );
            if rest.iter().any(|line| line.starts_with('{'))
                && (!is_complete || first_is_jsonl_record)
            {
                return Ok(ImportSourceFormat::Jsonl);
            }
            return Err(StoreError::Import(
                "invalid trailing content after JSON object".to_owned(),
            ));
        }
        // Single-line complete JSON object: classify by keys.
        return classify_single_object(&first_obj);
    }

    if is_complete {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(prefix) {
            return classify_single_object(&obj);
        }
        return Err(StoreError::Import(
            "malformed or truncated JSON object".to_owned(),
        ));
    }

    // Large pretty-printed JSON object exceeding the prefix window: scan top-level keys.
    let keys = scan_object_top_level_keys(prefix);
    classify_top_level_key_hints(&keys, prefix)
}

fn classify_single_object(obj: &serde_json::Map<String, Value>) -> StoreResult<ImportSourceFormat> {
    if obj.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT)
        && obj.contains_key("conversation")
        && obj.contains_key("messages")
    {
        return Ok(ImportSourceFormat::ShaleJson);
    }

    if obj.contains_key("chat-sessions") || obj.contains_key("chatSessions") {
        return Ok(ImportSourceFormat::Chatbox);
    }

    if obj.contains_key("indexedDB") || obj.contains_key("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if obj.contains_key("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }

    if obj.get("mapping").and_then(Value::as_object).is_some() {
        return Ok(ImportSourceFormat::ChatGpt);
    }

    if let Some(chat) = obj.get("chat").and_then(Value::as_object)
        && (chat.contains_key("history") || chat.contains_key("messages"))
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }

    if let Some(history) = obj.get("history").and_then(Value::as_object)
        && history.get("messages").and_then(Value::as_object).is_some()
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }

    if obj.get("topics").and_then(Value::as_array).is_some() {
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if let Some(convs) = obj.get("conversations").and_then(Value::as_array) {
        if let Some(first) = convs.first().and_then(Value::as_object) {
            if first.contains_key("mapping") {
                return Ok(ImportSourceFormat::ChatGpt);
            }
            if first.contains_key("chat_messages") {
                return Ok(ImportSourceFormat::Claude);
            }
            if first.get("chat").and_then(Value::as_object).is_some() {
                return Ok(ImportSourceFormat::OpenWebUi);
            }
        }
        return Ok(ImportSourceFormat::CherryStudio);
    }

    if obj.contains_key("role") && obj.contains_key("content") {
        return Ok(ImportSourceFormat::Jsonl);
    }

    if let Some(messages) = obj.get("messages").and_then(Value::as_array)
        && (messages.is_empty()
            || messages.iter().any(|m| {
                m.as_object()
                    .is_some_and(|mo| mo.contains_key("role") && mo.contains_key("content"))
            }))
    {
        return Ok(ImportSourceFormat::Jsonl);
    }

    Err(StoreError::Import(
        "unrecognized JSON export schema".to_owned(),
    ))
}

fn detect_array(prefix: &str, is_complete: bool) -> StoreResult<ImportSourceFormat> {
    if is_complete {
        let parsed: Value = serde_json::from_str(prefix)
            .map_err(|e| StoreError::Import(format!("malformed or truncated JSON array: {e}")))?;
        let arr = parsed
            .as_array()
            .ok_or_else(|| StoreError::Import("expected JSON array".to_owned()))?;
        if arr.is_empty() {
            return Err(StoreError::Import(
                "cannot auto-detect format of an empty JSON array".to_owned(),
            ));
        }
        for item in arr {
            if let Some(obj) = item.as_object()
                && let Ok(fmt) = classify_array_element(obj)
            {
                return Ok(fmt);
            }
        }
        return Err(StoreError::Import(
            "unrecognized JSON array export schema".to_owned(),
        ));
    }

    // Large array exceeding the prefix cap: parse the first element if it fits.
    let rest = prefix.trim_start();
    let after_bracket = rest.strip_prefix('[').unwrap_or(rest).trim_start();
    if after_bracket.starts_with('{') {
        let mut de = serde_json::Deserializer::from_str(after_bracket);
        if let Ok(Value::Object(obj)) = Value::deserialize(&mut de)
            && let Ok(fmt) = classify_array_element(&obj)
        {
            return Ok(fmt);
        }
        // Even the first element exceeded 256 KiB: scan its top-level keys.
        let keys = scan_object_top_level_keys(after_bracket);
        return classify_top_level_key_hints(&keys, after_bracket);
    }

    Err(StoreError::Import(
        "unrecognized JSON array export schema".to_owned(),
    ))
}

fn classify_array_element(obj: &serde_json::Map<String, Value>) -> StoreResult<ImportSourceFormat> {
    if obj.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT)
        && obj.contains_key("conversation")
    {
        return Ok(ImportSourceFormat::ShaleJson);
    }
    if obj.contains_key("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }
    if obj.get("mapping").and_then(Value::as_object).is_some()
        || (obj.contains_key("current_node") && obj.contains_key("create_time"))
    {
        return Ok(ImportSourceFormat::ChatGpt);
    }
    if let Some(chat) = obj.get("chat").and_then(Value::as_object)
        && (chat.contains_key("history") || chat.contains_key("messages"))
    {
        return Ok(ImportSourceFormat::OpenWebUi);
    }
    if obj.contains_key("chat-sessions") || obj.contains_key("chatSessions") {
        return Ok(ImportSourceFormat::Chatbox);
    }
    if obj.contains_key("indexedDB") || obj.contains_key("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    Err(StoreError::Import(
        "unrecognized JSON array element schema".to_owned(),
    ))
}

fn classify_top_level_key_hints(keys: &[String], prefix: &str) -> StoreResult<ImportSourceFormat> {
    let has = |needle: &str| keys.iter().any(|k| k == needle);
    if has("format") && prefix.contains(EXPORT_FORMAT) {
        return Ok(ImportSourceFormat::ShaleJson);
    }
    if has("chat-sessions") || has("chatSessions") {
        return Ok(ImportSourceFormat::Chatbox);
    }
    if has("indexedDB") || has("indexeddb") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    if has("chat_messages") {
        return Ok(ImportSourceFormat::Claude);
    }
    if has("mapping") {
        return Ok(ImportSourceFormat::ChatGpt);
    }
    if has("chat") {
        return Ok(ImportSourceFormat::OpenWebUi);
    }
    if has("topics") || has("conversations") {
        return Ok(ImportSourceFormat::CherryStudio);
    }
    if has("role") && has("content") {
        return Ok(ImportSourceFormat::Jsonl);
    }
    if has("messages") {
        return Ok(ImportSourceFormat::Jsonl);
    }
    Err(StoreError::Import(
        "unable to detect JSON export format from prefix".to_owned(),
    ))
}

/// Scans top-level keys of a JSON object in a possibly truncated UTF-8 prefix.
fn scan_object_top_level_keys(prefix: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let bytes = prefix.as_bytes();
    let mut i = 0usize;
    let mut depth: usize = 0;

    while i < bytes.len() && keys.len() < 32 {
        let b = bytes[i];
        if b == b'"' {
            let start = i + 1;
            i += 1;
            let mut escaped = false;
            while i < bytes.len() {
                let c = bytes[i];
                if escaped {
                    escaped = false;
                } else if c == b'\\' {
                    escaped = true;
                } else if c == b'"' {
                    break;
                }
                i += 1;
            }
            if i < bytes.len() && depth == 1 {
                let key_slice = &prefix[start..i];
                let mut look = i + 1;
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                if look < bytes.len() && bytes[look] == b':' {
                    keys.push(key_slice.to_owned());
                }
            }
            i += 1;
            continue;
        }
        match b {
            b'{' | b'[' => depth = depth.saturating_add(1),
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && !keys.is_empty() {
                    break;
                }
            }
            _ => {}
        }
        i += 1;
    }
    keys
}

fn detect_markdown(prefix: &str) -> StoreResult<ImportSourceFormat> {
    let mut active_fence: Option<(char, usize)> = None;
    for line in prefix.lines() {
        if update_fence_state(line, &mut active_fence) {
            continue;
        }
        if active_fence.is_some() {
            continue;
        }
        if parse_markdown_turn_header(line).is_some() {
            return Ok(ImportSourceFormat::Markdown);
        }
    }
    Err(StoreError::Import(
        "unable to detect import format (expected supported JSON, JSONL, or Markdown transcript)"
            .to_owned(),
    ))
}

// ---------------------------------------------------------------------------
// Input safety guards
// ---------------------------------------------------------------------------

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn trim_leading_ws(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|b| !b.is_ascii_whitespace()) {
        Some(idx) => &bytes[idx..],
        None => &[],
    }
}

/// Verifies that raw JSON/JSONL bytes never exceed `max_depth` nested containers.
fn check_json_depth(bytes: &[u8], max_depth: usize) -> StoreResult<()> {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth: usize = 0;

    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return Err(StoreError::Import(format!(
                        "JSON nesting depth exceeds maximum allowed limit of {max_depth}"
                    )));
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Intermediate representation & persistence
// ---------------------------------------------------------------------------

struct ParsedConversation {
    source_id: Option<String>,
    title: Option<String>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    body: ParsedBody,
}

enum ParsedBody {
    Linear(Vec<ParsedMessage>),
    Graph {
        nodes: Vec<ParsedGraphNode>,
        active_leaf_source_id: Option<String>,
    },
    NativeTree(ConversationTree),
}

struct ParsedMessage {
    source_id: Option<String>,
    role: Role,
    content: String,
    reasoning: Option<String>,
    model_id: Option<String>,
    provider_id: Option<ProviderKind>,
    created_at: Option<DateTime<Utc>>,
    attachments: Vec<Attachment>,
}

struct ParsedGraphNode {
    source_id: String,
    parent_source_id: Option<String>,
    children_order: Vec<String>,
    message: Option<ParsedMessage>,
}

fn format_namespace(format: ImportSourceFormat) -> &'static str {
    match format {
        ImportSourceFormat::ChatGpt => "chatgpt",
        ImportSourceFormat::Claude => "claude",
        ImportSourceFormat::CherryStudio => "cherrystudio",
        ImportSourceFormat::Chatbox => "chatbox",
        ImportSourceFormat::OpenWebUi => "openwebui",
        ImportSourceFormat::ShaleJson => "shale",
        ImportSourceFormat::Markdown => "markdown",
        ImportSourceFormat::Jsonl => "jsonl",
    }
}

/// Derives a deterministic UUID from `(kind, a, b)` using 128-bit FNV-1a.
fn derive_uuid(kind: &str, a: &str, b: &str) -> Uuid {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h: u128 = OFFSET;
    for byte in kind
        .bytes()
        .chain(std::iter::once(0))
        .chain(a.bytes())
        .chain(std::iter::once(0))
        .chain(b.bytes())
    {
        h ^= u128::from(byte);
        h = h.wrapping_mul(PRIME);
    }
    h ^= h >> 67;
    h = h.wrapping_mul(PRIME);
    h ^= h >> 59;
    uuid::Builder::from_custom_bytes(h.to_be_bytes()).into_uuid()
}

fn resolve_conversation_id(
    format: ImportSourceFormat,
    source_id: Option<&str>,
    fallback_fingerprint: &str,
) -> ConversationId {
    let ns = format!("{}-conversation", format_namespace(format));
    if let Some(id) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(uuid) = Uuid::parse_str(id) {
            return ConversationId::from_uuid(uuid);
        }
        return ConversationId::from_uuid(derive_uuid(&ns, id, ""));
    }
    ConversationId::from_uuid(derive_uuid(&ns, fallback_fingerprint, ""))
}

fn resolve_message_id(
    format: ImportSourceFormat,
    conv_id: ConversationId,
    source_id: Option<&str>,
    index: usize,
    force_derived: bool,
) -> MessageId {
    let ns = format!("{}-message", format_namespace(format));
    let conv_key = conv_id.to_string();
    if let Some(id) = source_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !force_derived && let Ok(uuid) = Uuid::parse_str(id) {
            return MessageId::from_uuid(uuid);
        }
        return MessageId::from_uuid(derive_uuid(&ns, &conv_key, id));
    }
    MessageId::from_uuid(derive_uuid(&ns, &conv_key, &format!("idx:{index}")))
}

fn truncate_title(text: &str) -> String {
    let single_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{}…", head.trim_end())
    } else {
        head
    }
}

fn compute_fingerprint(title: Option<&str>, messages: &[ParsedMessage]) -> String {
    let mut fp = String::new();
    if let Some(t) = title {
        fp.push_str(t.trim());
    }
    fp.push('\0');
    for msg in messages.iter().take(6) {
        fp.push_str(match msg.role {
            Role::System => "s:",
            Role::User => "u:",
            Role::Assistant => "a:",
            Role::Tool => "t:",
        });
        for ch in msg.content.chars().take(128) {
            fp.push(ch);
        }
        fp.push('\0');
    }
    fp.push_str(&messages.len().to_string());
    fp
}

fn materialize_conversation(
    format: ImportSourceFormat,
    parsed: ParsedConversation,
    report: &mut ImportReport,
) -> Option<ConversationTree> {
    match parsed.body {
        ParsedBody::NativeTree(tree) => {
            if tree.is_empty() {
                report.push_warning("skipped empty Shale JSON conversation");
                return None;
            }
            Some(tree)
        }
        ParsedBody::Linear(raw_msgs) => {
            let visible: Vec<ParsedMessage> = raw_msgs
                .into_iter()
                .filter(|m| !m.content.trim().is_empty())
                .collect();
            if visible.is_empty() {
                report.push_warning("skipped conversation with no visible messages");
                return None;
            }

            let fp = compute_fingerprint(parsed.title.as_deref(), &visible);
            let conv_id = resolve_conversation_id(format, parsed.source_id.as_deref(), &fp);

            let base_micros = parsed
                .created_at
                .map(|dt| dt.timestamp_micros())
                .or_else(|| {
                    visible
                        .iter()
                        .filter_map(|m| m.created_at.map(|dt| dt.timestamp_micros()))
                        .min()
                })
                .or_else(|| parsed.updated_at.map(|dt| dt.timestamp_micros()))
                .unwrap_or_else(|| Utc::now().timestamp_micros());

            let mut seen_ids: HashSet<MessageId> = HashSet::with_capacity(visible.len());
            let mut messages: Vec<Message> = Vec::with_capacity(visible.len());
            let mut prev_id: Option<MessageId> = None;
            let mut prev_micros: Option<i64> = None;

            for (idx, pm) in visible.into_iter().enumerate() {
                let mut msg_id =
                    resolve_message_id(format, conv_id, pm.source_id.as_deref(), idx, false);
                if !seen_ids.insert(msg_id) {
                    msg_id = resolve_message_id(format, conv_id, None, idx, true);
                    let mut salt = idx;
                    while !seen_ids.insert(msg_id) {
                        salt = salt.saturating_add(1);
                        msg_id = MessageId::from_uuid(derive_uuid(
                            "dedup-message",
                            &conv_id.to_string(),
                            &salt.to_string(),
                        ));
                    }
                }

                let own_micros = pm.created_at.map(|dt| dt.timestamp_micros());
                let t = match prev_micros {
                    Some(prev) => own_micros
                        .unwrap_or(prev.saturating_add(1))
                        .max(prev.saturating_add(1)),
                    None => own_micros.unwrap_or(base_micros),
                };
                prev_micros = Some(t);

                messages.push(Message {
                    id: msg_id,
                    conversation_id: conv_id,
                    parent_id: prev_id,
                    role: pm.role,
                    content: pm.content,
                    reasoning: pm.reasoning,
                    model_id: pm.model_id,
                    provider_id: pm.provider_id,
                    attachments: pm.attachments,
                    tool_calls: Vec::new(),
                    usage: None,
                    latency: None,
                    created_at: micros_to_dt(t),
                    status: MessageStatus::Complete,
                });
                prev_id = Some(msg_id);
            }

            let title = derive_title(parsed.title.as_deref(), &messages);
            let min_time = messages.first().map_or_else(Utc::now, |m| m.created_at);
            let max_time = messages.last().map_or(min_time, |m| m.created_at);

            let conversation = Conversation {
                id: conv_id,
                title,
                folder_id: None,
                pinned: false,
                preset_id: None,
                created_at: parsed.created_at.unwrap_or(min_time),
                updated_at: parsed.updated_at.unwrap_or(max_time),
                active_leaf: prev_id,
            };

            match ConversationTree::from_messages(conversation, messages) {
                Ok(tree) => Some(tree),
                Err(err) => {
                    report.push_warning(format!("skipped invalid conversation tree: {err}"));
                    None
                }
            }
        }
        ParsedBody::Graph {
            nodes,
            active_leaf_source_id,
        } => materialize_graph_conversation(
            format,
            parsed.source_id,
            parsed.title,
            parsed.created_at,
            parsed.updated_at,
            nodes,
            active_leaf_source_id,
            report,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn materialize_graph_conversation(
    format: ImportSourceFormat,
    source_id: Option<String>,
    title: Option<String>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    nodes: Vec<ParsedGraphNode>,
    active_leaf_source_id: Option<String>,
    report: &mut ImportReport,
) -> Option<ConversationTree> {
    if nodes.is_empty() {
        report.push_warning("skipped conversation with empty message graph");
        return None;
    }

    let mut node_map: HashMap<String, ParsedGraphNode> = HashMap::with_capacity(nodes.len());
    let mut insertion_order: Vec<String> = Vec::with_capacity(nodes.len());
    for node in nodes {
        if !node_map.contains_key(&node.source_id) {
            insertion_order.push(node.source_id.clone());
        }
        node_map.insert(node.source_id.clone(), node);
    }

    let kept_keys: HashSet<String> = node_map
        .iter()
        .filter_map(|(k, n)| {
            n.message
                .as_ref()
                .filter(|m| !m.content.trim().is_empty())
                .map(|_| k.clone())
        })
        .collect();

    if kept_keys.is_empty() {
        report.push_warning("skipped conversation with no visible messages");
        return None;
    }

    // Build pre-order traversal index for deterministic sibling ordering.
    let mut roots: Vec<String> = insertion_order
        .iter()
        .filter(|k| {
            node_map
                .get(*k)
                .and_then(|n| n.parent_source_id.as_deref())
                .is_none_or(|p| !node_map.contains_key(p))
        })
        .cloned()
        .collect();
    let mut visit_index: HashMap<String, usize> = HashMap::with_capacity(node_map.len());
    let starts: Vec<String> = roots
        .drain(..)
        .chain(insertion_order.iter().cloned())
        .collect();
    for start in starts {
        if visit_index.contains_key(&start) {
            continue;
        }
        let mut stack = vec![start];
        while let Some(key) = stack.pop() {
            if visit_index.contains_key(&key) {
                continue;
            }
            let idx = visit_index.len();
            visit_index.insert(key.clone(), idx);
            if let Some(node) = node_map.get(&key) {
                for child in node.children_order.iter().rev() {
                    if node_map.contains_key(child) {
                        stack.push(child.clone());
                    }
                }
            }
        }
    }

    // Resolve each kept node's nearest kept ancestor, walking through dropped nodes safely.
    let hop_cap = node_map.len().saturating_add(1);
    let resolve_ancestor = |start: Option<&str>| -> Option<String> {
        let mut visited: HashSet<&str> = HashSet::new();
        let mut cursor = start;
        for _ in 0..hop_cap {
            let key = cursor?;
            let node = node_map.get(key)?;
            if !visited.insert(key) {
                return None;
            }
            if kept_keys.contains(key) {
                return Some(key.to_owned());
            }
            cursor = node.parent_source_id.as_deref();
        }
        None
    };

    let mut kept_parent: HashMap<String, Option<String>> = HashMap::with_capacity(kept_keys.len());
    for key in &kept_keys {
        let raw_parent = node_map
            .get(key)
            .and_then(|n| n.parent_source_id.as_deref());
        let resolved = resolve_ancestor(raw_parent);
        if resolved.as_deref() == Some(key.as_str()) {
            report.push_warning("skipped conversation with self-referencing message node");
            return None;
        }
        kept_parent.insert(key.clone(), resolved);
    }

    // Build adjacency list and sort siblings by traversal order then timestamp.
    let mut children: HashMap<Option<String>, Vec<String>> = HashMap::new();
    for (key, parent) in &kept_parent {
        children
            .entry(parent.clone())
            .or_default()
            .push(key.clone());
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| {
            let va = visit_index.get(a).copied().unwrap_or(usize::MAX);
            let vb = visit_index.get(b).copied().unwrap_or(usize::MAX);
            va.cmp(&vb).then_with(|| a.cmp(b))
        });
    }

    // Assign strictly increasing timestamps via BFS so sibling order is preserved.
    let min_msg_micros = kept_keys
        .iter()
        .filter_map(|k| {
            node_map
                .get(k)
                .and_then(|n| n.message.as_ref())
                .and_then(|m| m.created_at)
                .map(|dt| dt.timestamp_micros())
        })
        .min();
    let base_root = created_at
        .map(|dt| dt.timestamp_micros())
        .or(min_msg_micros)
        .or_else(|| updated_at.map(|dt| dt.timestamp_micros()))
        .unwrap_or_else(|| Utc::now().timestamp_micros());

    let mut times: HashMap<String, i64> = HashMap::with_capacity(kept_keys.len());
    let mut queue: VecDeque<Option<String>> = VecDeque::new();
    queue.push_back(None);
    while let Some(parent) = queue.pop_front() {
        let parent_time = parent.as_ref().and_then(|p| times.get(p).copied());
        let mut last_sibling: Option<i64> = None;
        if let Some(child_keys) = children.get(&parent) {
            for key in child_keys {
                let own = node_map
                    .get(key)
                    .and_then(|n| n.message.as_ref())
                    .and_then(|m| m.created_at)
                    .map(|dt| dt.timestamp_micros());
                let mut t = match parent_time {
                    Some(pt) => own
                        .unwrap_or(pt.saturating_add(1))
                        .max(pt.saturating_add(1)),
                    None => own.unwrap_or(base_root),
                };
                if let Some(prev) = last_sibling {
                    t = t.max(prev.saturating_add(1));
                }
                last_sibling = Some(t);
                times.insert(key.clone(), t);
                queue.push_back(Some(key.clone()));
            }
        }
    }

    if times.len() != kept_keys.len() {
        report.push_warning("skipped conversation with cyclic parent references");
        return None;
    }

    let fp = format!("{}:{}", title.as_deref().unwrap_or(""), kept_keys.len());
    let conv_id = resolve_conversation_id(format, source_id.as_deref(), &fp);

    let mut sorted_keys: Vec<String> = kept_keys.iter().cloned().collect();
    sorted_keys.sort_by(|a, b| {
        let ta = times.get(a).copied().unwrap_or(0);
        let tb = times.get(b).copied().unwrap_or(0);
        let va = visit_index.get(a).copied().unwrap_or(usize::MAX);
        let vb = visit_index.get(b).copied().unwrap_or(usize::MAX);
        ta.cmp(&tb).then(va.cmp(&vb)).then_with(|| a.cmp(b))
    });

    let mut id_map: HashMap<String, MessageId> = HashMap::with_capacity(sorted_keys.len());
    let mut used_ids: HashSet<MessageId> = HashSet::with_capacity(sorted_keys.len());
    for (idx, key) in sorted_keys.iter().enumerate() {
        let mut mid = resolve_message_id(format, conv_id, Some(key), idx, false);
        if !used_ids.insert(mid) {
            mid = resolve_message_id(format, conv_id, Some(key), idx, true);
            used_ids.insert(mid);
        }
        id_map.insert(key.clone(), mid);
    }

    let mut messages: Vec<Message> = Vec::with_capacity(sorted_keys.len());
    for key in &sorted_keys {
        let Some(node) = node_map.get(key) else {
            continue;
        };
        let Some(pm) = node.message.as_ref() else {
            continue;
        };
        let Some(&msg_id) = id_map.get(key) else {
            continue;
        };
        let parent_id = kept_parent
            .get(key)
            .and_then(Option::as_ref)
            .and_then(|pk| id_map.get(pk).copied());
        let t = times.get(key).copied().unwrap_or(base_root);
        messages.push(Message {
            id: msg_id,
            conversation_id: conv_id,
            parent_id,
            role: pm.role,
            content: pm.content.clone(),
            reasoning: pm.reasoning.clone(),
            model_id: pm.model_id.clone(),
            provider_id: pm.provider_id,
            attachments: pm.attachments.clone(),
            tool_calls: Vec::new(),
            usage: None,
            latency: None,
            created_at: micros_to_dt(t),
            status: MessageStatus::Complete,
        });
    }

    let resolved_active_leaf = active_leaf_source_id.as_deref().and_then(|cur| {
        if kept_keys.contains(cur) {
            id_map.get(cur).copied()
        } else {
            resolve_ancestor(Some(cur)).and_then(|anc| id_map.get(&anc).copied())
        }
    });

    let min_time = times.values().copied().min().unwrap_or(base_root);
    let max_time = times.values().copied().max().unwrap_or(min_time);
    let final_title = derive_title(title.as_deref(), &messages);

    let conversation = Conversation {
        id: conv_id,
        title: final_title,
        folder_id: None,
        pinned: false,
        preset_id: None,
        created_at: created_at.unwrap_or_else(|| micros_to_dt(min_time)),
        updated_at: updated_at.unwrap_or_else(|| micros_to_dt(max_time)),
        active_leaf: resolved_active_leaf,
    };

    match ConversationTree::from_messages(conversation, messages) {
        Ok(tree) => Some(tree),
        Err(err) => {
            report.push_warning(format!("skipped invalid graph conversation: {err}"));
            None
        }
    }
}

fn derive_title(explicit: Option<&str>, messages: &[Message]) -> String {
    explicit
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == Role::User)
                .or_else(|| messages.first())
                .map(|m| truncate_title(&m.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Untitled".to_owned())
}

fn persist_tree_tx(
    tx: &rusqlite::Transaction<'_>,
    format: ImportSourceFormat,
    mut tree: ConversationTree,
    skip_existing: bool,
    report: &mut ImportReport,
) -> StoreResult<Option<ConversationId>> {
    let orig_conv_id = tree.conversation().id;
    let exists = conversation_exists_tx(tx, orig_conv_id)?;
    let needs_remap = if exists {
        if skip_existing {
            report.skipped += 1;
            return Ok(None);
        }
        true
    } else {
        let mut msg_collision = false;
        for msg in tree.all_messages() {
            let hit: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM messages WHERE id = ?1",
                    [msg.id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            if hit.is_some() {
                msg_collision = true;
                break;
            }
        }
        msg_collision
    };

    if needs_remap {
        tree = remap_tree_ids(tree, exists, format)?;
    }

    // Ensure foreign-key integrity if an imported Shale conversation references a folder
    // that does not exist in the destination database.
    let mut conv = tree.conversation().clone();
    if let Some(folder_id) = conv.folder_id {
        let folder_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM folders WHERE id = ?1",
                [folder_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if folder_exists.is_none() {
            conv.folder_id = None;
            report.push_warning(format!(
                "cleared missing folder_id {folder_id} on imported conversation {}",
                conv.id
            ));
        }
    }

    let mut messages: Vec<&Message> = tree.all_messages().collect();
    messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    insert_conversation_tx(tx, &conv)?;
    for msg in &messages {
        insert_message_tx(tx, msg)?;
    }

    report.conversations_imported += 1;
    report.messages_imported += messages.len() as u64;
    Ok(Some(conv.id))
}

fn remap_tree_ids(
    tree: ConversationTree,
    new_conversation_id: bool,
    format: ImportSourceFormat,
) -> StoreResult<ConversationTree> {
    let mut conv = tree.conversation().clone();
    if new_conversation_id {
        conv.id = ConversationId::new();
    }
    let conv_key = conv.id.to_string();
    let ns = format!("{}-remapped-message", format_namespace(format));

    let mut sorted: Vec<Message> = tree.all_messages().cloned().collect();
    sorted.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));

    let mut id_map: HashMap<MessageId, MessageId> = HashMap::with_capacity(sorted.len());
    for (idx, msg) in sorted.iter().enumerate() {
        let new_id = if new_conversation_id {
            MessageId::new()
        } else {
            MessageId::from_uuid(derive_uuid(&ns, &conv_key, &format!("{}:{idx}", msg.id)))
        };
        id_map.insert(msg.id, new_id);
    }

    for msg in &mut sorted {
        msg.conversation_id = conv.id;
        if let Some(&mapped) = id_map.get(&msg.id) {
            msg.id = mapped;
        }
        msg.parent_id = msg.parent_id.and_then(|pid| id_map.get(&pid).copied());
        // Remapped trees duplicate existing conversation/message rows in this store;
        // clear usage and latency so cost analytics do not double-count spend.
        msg.usage = None;
        msg.latency = None;
    }
    conv.active_leaf = conv.active_leaf.and_then(|lid| id_map.get(&lid).copied());

    Ok(ConversationTree::from_messages(conv, sorted)?)
}

// ---------------------------------------------------------------------------
// Shared normalization helpers
// ---------------------------------------------------------------------------

fn micros_to_dt(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or(DateTime::UNIX_EPOCH)
}

fn parse_role(raw: &str) -> Option<Role> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" | "human" | "you" | "prompt" => Some(Role::User),
        "assistant" | "ai" | "bot" | "model" | "claude" | "chatgpt" | "gpt" | "gemini" => {
            Some(Role::Assistant)
        }
        "system" | "developer" => Some(Role::System),
        "tool" | "function" => Some(Role::Tool),
        _ => None,
    }
}

fn infer_provider(
    role: Role,
    model_id: Option<&str>,
    default_provider: Option<ProviderKind>,
) -> Option<ProviderKind> {
    if role != Role::Assistant {
        return None;
    }
    if let Some(model) = model_id.map(str::trim).filter(|m| !m.is_empty()) {
        let lower = model.to_ascii_lowercase();
        if lower.contains('/') {
            return Some(ProviderKind::OpenRouter);
        }
        if lower.starts_with("claude") {
            return Some(ProviderKind::Anthropic);
        }
        if lower.starts_with("gpt")
            || lower.starts_with("o1")
            || lower.starts_with("o3")
            || lower.starts_with("o4")
            || lower.starts_with("chatgpt")
        {
            return Some(ProviderKind::OpenAi);
        }
        if lower.starts_with("gemini") || lower.starts_with("gemma") {
            return Some(ProviderKind::Google);
        }
    }
    default_provider
}

fn parse_timestamp_str(raw: &str) -> Option<DateTime<Utc>> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f UTC",
        "%Y-%m-%d %H:%M UTC",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    if let Ok(num) = s.parse::<f64>() {
        return parse_unix_number(num);
    }
    None
}

fn parse_unix_number(num: f64) -> Option<DateTime<Utc>> {
    if !num.is_finite() || num < 0.0 {
        return None;
    }
    // Seconds (0 .. 1e11), milliseconds (1e11 .. 1e14), microseconds (1e14 .. 1e17), nanoseconds (1e17 .. 1e20)
    let micros = if num < 1.0e11 {
        (num * 1_000_000.0).round() as i64
    } else if num < 1.0e14 {
        (num * 1_000.0).round() as i64
    } else if num < 1.0e17 {
        num.round() as i64
    } else if num < 1.0e20 {
        (num / 1_000.0).round() as i64
    } else {
        return None;
    };
    DateTime::from_timestamp_micros(micros)
}

fn first_trimmed_non_empty<'a>(
    candidates: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<String> {
    for cand in candidates.into_iter().flatten() {
        let trimmed = cand.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Lenient typed deserialization primitives (zero full-file Value DOM)
// ---------------------------------------------------------------------------

/// Deserializes a JSON object into `Some(T)`, or consumes and discards any
/// non-object JSON value (`null`, scalar, array) into `None` without failing
/// the parent stream.
struct OptionObject<T>(Option<T>);

impl<T> Default for OptionObject<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for OptionObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptionObjectVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for OptionObjectVisitor<T> {
            type Value = OptionObject<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object or ignored non-object value")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(|v| OptionObject(Some(v)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptionObject(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionObject(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(OptionObjectVisitor(PhantomData))
    }
}

/// Deserializes a JSON string into `Some(String)` and discards any non-string
/// value (`null`, number, bool, array, object) without allocating.
#[derive(Default)]
struct LenientOptString(Option<String>);

impl<'de> Deserialize<'de> for LenientOptString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;

        impl<'de> Visitor<'de> for StrVisitor {
            type Value = LenientOptString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(LenientOptString(Some(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptString(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientOptString(None))
            }
        }

        deserializer.deserialize_any(StrVisitor)
    }
}

fn de_lenient_opt_string<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    LenientOptString::deserialize(deserializer).map(|v| v.0)
}

#[derive(Default)]
struct LenientOptU64(Option<u64>);

impl<'de> Deserialize<'de> for LenientOptU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct U64Visitor;

        impl<'de> Visitor<'de> for U64Visitor {
            type Value = LenientOptU64;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional unsigned integer")
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(Some(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(u64::try_from(v).ok()))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientOptU64(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientOptU64(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientOptU64(None))
            }
        }

        deserializer.deserialize_any(U64Visitor)
    }
}

fn de_lenient_opt_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    LenientOptU64::deserialize(deserializer).map(|v| v.0)
}

fn de_lenient_opt_vec<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct OptVecVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for OptVecVisitor<T> {
        type Value = Option<Vec<T>>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an optional JSON array")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(elem) = seq.next_element::<T>()? {
                out.push(elem);
            }
            Ok(Some(out))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(None)
        }

        fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
            d.deserialize_any(self)
        }
    }

    deserializer.deserialize_any(OptVecVisitor(PhantomData))
}

fn de_lenient_opt_string_vec<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    let raw: Option<Vec<LenientOptString>> = de_lenient_opt_vec(deserializer)?;
    Ok(raw.map(|items| items.into_iter().filter_map(|s| s.0).collect()))
}

/// Deserializes ISO-8601 / RFC 3339 / numeric Unix timestamps directly without
/// constructing an intermediate `serde_json::Value`.
#[derive(Default)]
struct RawTimestamp(Option<DateTime<Utc>>);

impl<'de> Deserialize<'de> for RawTimestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TsVisitor;

        impl<'de> Visitor<'de> for TsVisitor {
            type Value = RawTimestamp;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a timestamp string or Unix number")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_timestamp_str(v)))
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v as f64)))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v as f64)))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                Ok(RawTimestamp(parse_unix_number(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawTimestamp(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawTimestamp(None))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(RawTimestamp(None))
            }
        }

        deserializer.deserialize_any(TsVisitor)
    }
}

/// Deserializes a model identifier from either a plain string or an object
/// carrying `id` / `model` / `name` / `slug`.
#[derive(Default)]
struct RawModelName(Option<String>);

impl<'de> Deserialize<'de> for RawModelName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ModelVisitor;

        impl<'de> Visitor<'de> for ModelVisitor {
            type Value = RawModelName;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a model name string or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let trimmed = v.trim();
                Ok(RawModelName(
                    (!trimmed.is_empty()).then(|| trimmed.to_owned()),
                ))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id: Option<String> = None;
                let mut model: Option<String> = None;
                let mut name: Option<String> = None;
                let mut slug: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => id = map.next_value::<LenientOptString>()?.0,
                        "model" => model = map.next_value::<LenientOptString>()?.0,
                        "name" => name = map.next_value::<LenientOptString>()?.0,
                        "slug" => slug = map.next_value::<LenientOptString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawModelName(first_trimmed_non_empty([
                    id.as_deref(),
                    model.as_deref(),
                    name.as_deref(),
                    slug.as_deref(),
                ])))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawModelName(None))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawModelName(None))
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(ModelVisitor)
    }
}

/// Typed structured content block (`text`, `main_text`, `thinking`, `reasoning`,
/// `image`, etc.), also reused for Cherry Studio `message_blocks`.
#[derive(Deserialize, Default)]
struct RawContentBlock {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(
        default,
        rename = "messageId",
        deserialize_with = "de_lenient_opt_string"
    )]
    message_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    message_id: Option<String>,
    #[serde(default, rename = "type", deserialize_with = "de_lenient_opt_string")]
    block_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    text: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    content: Option<String>,
}

impl RawContentBlock {
    fn extract_into(&self, text_parts: &mut Vec<String>, reasoning_parts: &mut Vec<String>) {
        let ptype = self
            .block_type
            .as_deref()
            .unwrap_or("text")
            .to_ascii_lowercase();
        match ptype.as_str() {
            "thinking" | "reasoning" | "thought" => {
                if let Some(t) = self
                    .thinking
                    .as_deref()
                    .or(self.text.as_deref())
                    .or(self.content.as_deref())
                    .filter(|s| !s.trim().is_empty())
                {
                    reasoning_parts.push(t.to_owned());
                }
            }
            "text" | "main_text" | "output_text" | "input_text" | "markdown" => {
                if let Some(t) = self
                    .text
                    .as_deref()
                    .or(self.content.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    text_parts.push(t.to_owned());
                }
            }
            "image" | "image_url" => {
                text_parts.push("*[image omitted]*".to_owned());
            }
            _ => {}
        }
    }
}

fn extract_blocks_content_and_reasoning<'a>(
    blocks: impl IntoIterator<Item = &'a RawContentBlock>,
) -> (String, Option<String>) {
    let mut text_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    for block in blocks {
        block.extract_into(&mut text_parts, &mut reasoning_parts);
    }
    let reasoning = if reasoning_parts.is_empty() {
        None
    } else {
        Some(reasoning_parts.join("\n\n"))
    };
    (text_parts.join("\n"), reasoning)
}

enum RawContentPart {
    Text(String),
    Block(RawContentBlock),
    Ignored,
}

impl<'de> Deserialize<'de> for RawContentPart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PartVisitor;

        impl<'de> Visitor<'de> for PartVisitor {
            type Value = RawContentPart;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a content part string or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawContentPart::Text(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawContentPart::Text(v))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawContentBlock::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(RawContentPart::Block)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawContentPart::Ignored)
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContentPart::Ignored)
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(PartVisitor)
    }
}

/// Deserializes message content from a plain string, an array of content
/// blocks, or a `{ text | content }` object directly into extracted text and
/// optional reasoning without allocating a `serde_json::Value` tree.
#[derive(Default)]
enum RawContent {
    #[default]
    Empty,
    Str(String),
    Blocks {
        text: String,
        reasoning: Option<String>,
    },
    Obj(String),
}

impl RawContent {
    fn into_content_and_reasoning(self) -> (String, Option<String>) {
        match self {
            Self::Empty => (String::new(), None),
            Self::Str(s) | Self::Obj(s) => (s, None),
            Self::Blocks { text, reasoning } => (text, reasoning),
        }
    }

    fn into_plain_string(self) -> Option<String> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for RawContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = RawContent;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("message content string, block array, or object")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawContent::Str(v.to_owned()))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawContent::Str(v))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut text_parts: Vec<String> = Vec::new();
                let mut reasoning_parts: Vec<String> = Vec::new();
                while let Some(part) = seq.next_element::<RawContentPart>()? {
                    match part {
                        RawContentPart::Text(s) if !s.is_empty() => text_parts.push(s),
                        RawContentPart::Block(block) => {
                            block.extract_into(&mut text_parts, &mut reasoning_parts);
                        }
                        RawContentPart::Text(_) | RawContentPart::Ignored => {}
                    }
                }
                let reasoning = if reasoning_parts.is_empty() {
                    None
                } else {
                    Some(reasoning_parts.join("\n\n"))
                };
                Ok(RawContent::Blocks {
                    text: text_parts.join("\n"),
                    reasoning,
                })
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut text: Option<String> = None;
                let mut content: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "text" => text = map.next_value::<LenientOptString>()?.0,
                        "content" => content = map.next_value::<LenientOptString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(RawContent::Obj(text.or(content).unwrap_or_default()))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawContent::Empty)
            }

            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

fn stream_json_format<'de, R: serde_json::de::Read<'de>>(
    format: ImportSourceFormat,
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    match format {
        ImportSourceFormat::Claude => stream_claude(de, persister),
        ImportSourceFormat::CherryStudio => stream_cherry_studio(de, persister),
        ImportSourceFormat::Chatbox => stream_chatbox(de, persister),
        ImportSourceFormat::OpenWebUi => stream_open_webui(de, persister),
        ImportSourceFormat::ShaleJson => stream_shale_json(de, persister),
        _ => unreachable!("non-JSON format dispatched to stream_json_format"),
    }
}

// ---------------------------------------------------------------------------
// Parser 1: Claude (`conversations.json`) — streaming typed deserialization
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawClaudeConversation {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default)]
    model: RawModelName,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    current_leaf_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    chat_messages: Option<Vec<OptionObject<RawClaudeMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawClaudeMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_message_uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    text: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    attachments: Option<Vec<OptionObject<RawClaudeAttachment>>>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    files: Option<Vec<OptionObject<RawClaudeFile>>>,
}

#[derive(Deserialize, Default)]
struct RawClaudeAttachment {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    file_size: Option<u64>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    size: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawClaudeFile {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    file_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    mime_type: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_u64")]
    file_size: Option<u64>,
}

fn process_claude_conversation(
    raw: RawClaudeConversation,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    let source_id = first_trimmed_non_empty([raw.uuid.as_deref(), raw.id.as_deref()]);
    let title = first_trimmed_non_empty([raw.name.as_deref(), raw.title.as_deref()]);
    let created_at = raw.created_at.0;
    let updated_at = raw.updated_at.0;
    let conv_model = raw.model.0;
    let active_leaf = first_trimmed_non_empty([raw.current_leaf_message_uuid.as_deref()]);

    let Some(raw_msgs) = raw.chat_messages else {
        persister.record_skipped(Some(
            "skipped Claude conversation missing chat_messages array".to_owned(),
        ));
        return Ok(());
    };

    // Detect whether this Claude conversation carries valid parent_message_uuid links.
    let mut msg_ids: HashSet<String> = HashSet::new();
    for rm in &raw_msgs {
        if let Some(ref m) = rm.0
            && let Some(id) = first_trimmed_non_empty([m.uuid.as_deref(), m.id.as_deref()])
        {
            msg_ids.insert(id);
        }
    }
    let has_tree_links = raw_msgs.iter().any(|rm| {
        rm.0.as_ref()
            .and_then(|m| {
                first_trimmed_non_empty([m.parent_message_uuid.as_deref(), m.parent_id.as_deref()])
            })
            .is_some_and(|p| msg_ids.contains(&p))
    });

    let mut parsed_linear: Vec<ParsedMessage> = Vec::new();
    let mut parsed_nodes: Vec<ParsedGraphNode> = Vec::new();
    let mut children_map: HashMap<String, Vec<String>> = HashMap::new();

    for (idx, rm) in raw_msgs.into_iter().enumerate() {
        let Some(m) = rm.0 else {
            persister.push_warning("skipped malformed message in Claude conversation");
            continue;
        };
        let role_raw = m.sender.as_deref().or(m.role.as_deref()).unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            persister.push_warning(format!(
                "skipped Claude message with unknown sender {role_raw:?}"
            ));
            continue;
        };

        let (content_from_blocks, reasoning) = m.content.map_or_else(
            || (String::new(), None),
            RawContent::into_content_and_reasoning,
        );
        let fallback_text = m.text.unwrap_or_default();
        let content = if !content_from_blocks.trim().is_empty() {
            content_from_blocks
        } else {
            fallback_text
        };

        let msg_source_id = first_trimmed_non_empty([m.uuid.as_deref(), m.id.as_deref()]);
        let model_id = if role == Role::Assistant {
            m.model.0.or_else(|| conv_model.clone())
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), Some(ProviderKind::Anthropic));
        let msg_time = m.created_at.0.or(m.updated_at.0);
        let attachments = parse_claude_attachments(
            m.attachments.as_deref(),
            m.files.as_deref(),
            msg_source_id.as_deref(),
            idx,
        );
        let parent_id_raw =
            first_trimmed_non_empty([m.parent_message_uuid.as_deref(), m.parent_id.as_deref()]);

        let pm = ParsedMessage {
            source_id: msg_source_id.clone(),
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at: msg_time,
            attachments,
        };

        if has_tree_links {
            let node_id = msg_source_id.unwrap_or_else(|| format!("claude-node-{idx}"));
            let parent_id = parent_id_raw.filter(|p| msg_ids.contains(p));
            if let Some(ref pid) = parent_id {
                children_map
                    .entry(pid.clone())
                    .or_default()
                    .push(node_id.clone());
            }
            parsed_nodes.push(ParsedGraphNode {
                source_id: node_id,
                parent_source_id: parent_id,
                children_order: Vec::new(),
                message: Some(pm),
            });
        } else {
            parsed_linear.push(pm);
        }
    }

    let conv = if has_tree_links {
        for node in &mut parsed_nodes {
            if let Some(kids) = children_map.remove(&node.source_id) {
                node.children_order = kids;
            }
        }
        ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Graph {
                nodes: parsed_nodes,
                active_leaf_source_id: active_leaf,
            },
        }
    } else {
        ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(parsed_linear),
        }
    };

    persister.push_parsed(conv)
}

fn stream_claude_array<'de, A: SeqAccess<'de>>(
    mut seq: A,
    persister: &mut BatchPersister<'_>,
    error: &mut Option<StoreError>,
) -> Result<(), A::Error> {
    while let Some(item) = seq.next_element::<OptionObject<RawClaudeConversation>>()? {
        match item.0 {
            Some(conv) => {
                if let Err(e) = process_claude_conversation(conv, persister) {
                    *error = Some(e);
                    return Err(de::Error::custom("import aborted"));
                }
            }
            None => {
                persister
                    .record_skipped(Some("skipped non-object entry in Claude export".to_owned()));
            }
        }
    }
    Ok(())
}

fn stream_claude<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    struct ClaudeConversationsSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ClaudeConversationsSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct ArrVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                streamed: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for ArrVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON array of Claude conversations")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    stream_claude_array(seq, self.persister, self.error)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                    d.deserialize_any(self)
                }
            }
            deserializer.deserialize_any(ArrVisitor {
                persister: self.persister,
                streamed: self.streamed,
                error: self.error,
            })
        }
    }

    struct ClaudeRootSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ClaudeRootSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                error: &'a mut Option<StoreError>,
            }

            impl<'de> Visitor<'de> for RootVisitor<'_, '_> {
                type Value = ();

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Claude JSON array or conversation object")
                }

                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    stream_claude_array(seq, self.persister, self.error)
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    let mut streamed_array = false;
                    let mut single = RawClaudeConversation::default();

                    while let Some(key) = map.next_key::<String>()? {
                        if key == "conversations" && !streamed_array {
                            map.next_value_seed(ClaudeConversationsSeed {
                                persister: self.persister,
                                streamed: &mut streamed_array,
                                error: self.error,
                            })?;
                            continue;
                        }
                        if streamed_array {
                            let _ = map.next_value::<IgnoredAny>()?;
                            continue;
                        }
                        match key.as_str() {
                            "uuid" => single.uuid = map.next_value::<LenientOptString>()?.0,
                            "id" => single.id = map.next_value::<LenientOptString>()?.0,
                            "name" => single.name = map.next_value::<LenientOptString>()?.0,
                            "title" => single.title = map.next_value::<LenientOptString>()?.0,
                            "created_at" => single.created_at = map.next_value()?,
                            "updated_at" => single.updated_at = map.next_value()?,
                            "model" => single.model = map.next_value()?,
                            "current_leaf_message_uuid" => {
                                single.current_leaf_message_uuid =
                                    map.next_value::<LenientOptString>()?.0;
                            }
                            "chat_messages" => {
                                #[derive(Deserialize)]
                                struct Wrap(
                                    #[serde(deserialize_with = "de_lenient_opt_vec")]
                                    Option<Vec<OptionObject<RawClaudeMessage>>>,
                                );
                                single.chat_messages = map.next_value::<Wrap>()?.0;
                            }
                            _ => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }

                    if !streamed_array
                        && let Err(e) = process_claude_conversation(single, self.persister)
                    {
                        *self.error = Some(e);
                        return Err(de::Error::custom("import aborted"));
                    }
                    Ok(())
                }

                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }

                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Claude export must be a JSON array or conversation object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
            }

            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                error: self.error,
            })
        }
    }

    let mut error: Option<StoreError> = None;
    let res = ClaudeRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;
    Ok(())
}

fn parse_claude_attachments(
    raw_attachments: Option<&[OptionObject<RawClaudeAttachment>]>,
    raw_files: Option<&[OptionObject<RawClaudeFile>]>,
    msg_id: Option<&str>,
    msg_idx: usize,
) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let salt = msg_id.unwrap_or("msg");

    if let Some(arr) = raw_attachments {
        for (i, a) in arr.iter().enumerate() {
            if let Some(ref ao) = a.0 {
                let name = first_trimmed_non_empty([ao.file_name.as_deref(), ao.name.as_deref()])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type =
                    first_trimmed_non_empty([ao.file_type.as_deref(), ao.mime_type.as_deref()])
                        .unwrap_or_else(|| "application/octet-stream".to_owned());
                let size_bytes = ao.file_size.or(ao.size).unwrap_or(0);
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-attachment",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes,
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    if let Some(files) = raw_files {
        for (i, f) in files.iter().enumerate() {
            if let Some(ref fo) = f.0
                && let Some(name) =
                    first_trimmed_non_empty([fo.file_name.as_deref(), fo.name.as_deref()])
            {
                let mime_type =
                    first_trimmed_non_empty([fo.file_type.as_deref(), fo.mime_type.as_deref()])
                        .unwrap_or_else(|| guess_mime_from_name(&name).to_owned());
                attachments.push(Attachment {
                    id: AttachmentId::from_uuid(derive_uuid(
                        "claude-file",
                        salt,
                        &format!("{msg_idx}:{i}:{name}"),
                    )),
                    name,
                    kind: if mime_type.starts_with("image/") {
                        AttachmentKind::Image
                    } else {
                        AttachmentKind::File
                    },
                    mime_type,
                    size_bytes: fo.file_size.unwrap_or(0),
                    path: None,
                    data_base64: None,
                });
            }
        }
    }

    attachments
}

fn guess_mime_from_name(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

// ---------------------------------------------------------------------------
// Parser 2: Cherry Studio (`indexedDB` backup or flat `topics`/`conversations`)
// ---------------------------------------------------------------------------

enum RawCherryBlockRef {
    Id(String),
    Inline(RawContentBlock),
    Ignored,
}

impl<'de> Deserialize<'de> for RawCherryBlockRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefVisitor;
        impl<'de> Visitor<'de> for RefVisitor {
            type Value = RawCherryBlockRef;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a block id string or inline block object")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Id(v.to_owned()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Id(v))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RawContentBlock::deserialize(de::value::MapAccessDeserializer::new(map))
                    .map(RawCherryBlockRef::Inline)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawCherryBlockRef::Ignored)
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(RefVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawCherryMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(
        default,
        rename = "topicId",
        deserialize_with = "de_lenient_opt_string"
    )]
    topic_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    topic_id: Option<String>,
    #[serde(
        default,
        rename = "conversationId",
        deserialize_with = "de_lenient_opt_string"
    )]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(
        default,
        rename = "reasoningContent",
        deserialize_with = "de_lenient_opt_string"
    )]
    reasoning_content_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    blocks: Option<Vec<RawCherryBlockRef>>,
    #[serde(default)]
    model: RawModelName,
    #[serde(
        default,
        rename = "modelId",
        deserialize_with = "de_lenient_opt_string"
    )]
    model_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    model_id: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

#[derive(Deserialize, Default)]
struct RawCherryTopic {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(
        default,
        rename = "topicId",
        deserialize_with = "de_lenient_opt_string"
    )]
    topic_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "updatedAt")]
    updated_at_camel: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawCherryMessage>>>,
}

#[derive(Default)]
struct CherryBlockIndex {
    blocks: Vec<RawContentBlock>,
    by_id: HashMap<String, usize>,
    by_msg: HashMap<String, Vec<usize>>,
}

impl CherryBlockIndex {
    fn insert(&mut self, map_key: Option<String>, block: RawContentBlock) {
        let idx = self.blocks.len();
        let id = map_key.or_else(|| first_trimmed_non_empty([block.id.as_deref()]));
        let msg_id = first_trimmed_non_empty([
            block.message_id_camel.as_deref(),
            block.message_id.as_deref(),
        ]);
        self.blocks.push(block);
        if let Some(id) = id {
            self.by_id.insert(id, idx);
        }
        if let Some(mid) = msg_id {
            self.by_msg.entry(mid).or_default().push(idx);
        }
    }
}

impl<'de> Deserialize<'de> for CherryBlockIndex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlocksVisitor;
        impl<'de> Visitor<'de> for BlocksVisitor {
            type Value = CherryBlockIndex;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio message_blocks array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut index = CherryBlockIndex::default();
                while let Some(item) = seq.next_element::<OptionObject<RawContentBlock>>()? {
                    if let Some(block) = item.0 {
                        index.insert(None, block);
                    }
                }
                Ok(index)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut index = CherryBlockIndex::default();
                while let Some((k, item)) =
                    map.next_entry::<String, OptionObject<RawContentBlock>>()?
                {
                    if let Some(block) = item.0 {
                        index.insert(Some(k), block);
                    }
                }
                Ok(index)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryBlockIndex::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(BlocksVisitor)
    }
}

#[derive(Default)]
struct CherryMessagesByTopic {
    by_topic: HashMap<String, Vec<OptionObject<RawCherryMessage>>>,
    topic_order: Vec<String>,
}

impl<'de> Deserialize<'de> for CherryMessagesByTopic {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MsgsVisitor;
        impl<'de> Visitor<'de> for MsgsVisitor {
            type Value = CherryMessagesByTopic;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio indexedDB.messages array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = CherryMessagesByTopic::default();
                while let Some(item) = seq.next_element::<OptionObject<RawCherryMessage>>()? {
                    if let Some(m) = item.0 {
                        let tid = first_trimmed_non_empty([
                            m.topic_id_camel.as_deref(),
                            m.topic_id.as_deref(),
                            m.conversation_id.as_deref(),
                        ])
                        .unwrap_or_else(|| "default-topic".to_owned());
                        if !out.by_topic.contains_key(&tid) {
                            out.topic_order.push(tid.clone());
                        }
                        out.by_topic
                            .entry(tid)
                            .or_default()
                            .push(OptionObject(Some(m)));
                    }
                }
                Ok(out)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                struct OptMsgArr(
                    #[serde(deserialize_with = "de_lenient_opt_vec")]
                    Option<Vec<OptionObject<RawCherryMessage>>>,
                );
                let mut out = CherryMessagesByTopic::default();
                while let Some((tid, arr)) = map.next_entry::<String, OptMsgArr>()? {
                    if let Some(msgs) = arr.0 {
                        if !out.by_topic.contains_key(&tid) {
                            out.topic_order.push(tid.clone());
                        }
                        out.by_topic.entry(tid).or_default().extend(msgs);
                    }
                }
                Ok(out)
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryMessagesByTopic::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(MsgsVisitor)
    }
}

#[derive(Default)]
struct CherryTopicsList(Vec<OptionObject<RawCherryTopic>>);

impl<'de> Deserialize<'de> for CherryTopicsList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TopicsVisitor;
        impl<'de> Visitor<'de> for TopicsVisitor {
            type Value = CherryTopicsList;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Cherry Studio indexedDB.topics array or map")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(item) = seq.next_element::<OptionObject<RawCherryTopic>>()? {
                    out.push(item);
                }
                Ok(CherryTopicsList(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some((_, item)) =
                    map.next_entry::<IgnoredAny, OptionObject<RawCherryTopic>>()?
                {
                    out.push(item);
                }
                Ok(CherryTopicsList(out))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(CherryTopicsList::default())
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(TopicsVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawCherryIndexedDb {
    #[serde(default)]
    message_blocks: CherryBlockIndex,
    #[serde(default)]
    messages: CherryMessagesByTopic,
    #[serde(default)]
    topics: CherryTopicsList,
}

#[derive(Deserialize, Default)]
struct RawCherryLocalStorage {
    #[serde(
        default,
        rename = "persist:cherry-studio",
        deserialize_with = "de_lenient_opt_string"
    )]
    persist_cherry_studio: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawCherryPersist {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    assistants: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawCherryAssistantsState {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    assistants: Option<Vec<OptionObject<RawCherryAssistant>>>,
}

#[derive(Deserialize, Default)]
struct RawCherryAssistant {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    topics: Option<Vec<OptionObject<RawCherryLocalTopic>>>,
}

#[derive(Deserialize, Default)]
struct RawCherryLocalTopic {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
}

fn extract_cherry_localstorage_topic_names(ls: &RawCherryLocalStorage) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(persist_raw) = ls.persist_cherry_studio.as_deref() else {
        return names;
    };
    let Ok(OptionObject(Some(persist))) =
        serde_json::from_str::<OptionObject<RawCherryPersist>>(persist_raw)
    else {
        return names;
    };
    let Some(assistants_raw) = persist.assistants.as_deref() else {
        return names;
    };
    let Ok(OptionObject(Some(assistants_obj))) =
        serde_json::from_str::<OptionObject<RawCherryAssistantsState>>(assistants_raw)
    else {
        return names;
    };
    if let Some(assistants) = assistants_obj.assistants {
        for assistant in assistants {
            if let Some(asst) = assistant.0
                && let Some(topics) = asst.topics
            {
                for topic in topics {
                    if let Some(t) = topic.0
                        && let (Some(id), Some(name)) = (
                            first_trimmed_non_empty([t.id.as_deref()]),
                            first_trimmed_non_empty([t.name.as_deref(), t.title.as_deref()]),
                        )
                    {
                        names.insert(id, name);
                    }
                }
            }
        }
    }
    names
}

fn convert_cherry_messages(
    raw_msgs: Vec<OptionObject<RawCherryMessage>>,
    block_index: &CherryBlockIndex,
    report: &mut ImportReport,
) -> Vec<ParsedMessage> {
    let mut out = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(m) = rm.0 else {
            report.push_warning("skipped malformed Cherry Studio message");
            continue;
        };
        let role_raw = m.role.as_deref().unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            report.push_warning(format!(
                "skipped Cherry Studio message with unknown role {role_raw:?}"
            ));
            continue;
        };

        let msg_id = first_trimmed_non_empty([m.id.as_deref(), m.uuid.as_deref()]);
        let (mut content, mut reasoning) = m.content.map_or_else(
            || (String::new(), None),
            RawContent::into_content_and_reasoning,
        );

        if reasoning.is_none() {
            reasoning = first_trimmed_non_empty([
                m.reasoning_content.as_deref(),
                m.reasoning_content_camel.as_deref(),
                m.reasoning.as_deref(),
            ]);
        }

        // Resolve Cherry Studio v1.2+ message blocks if content is empty or blocks are linked.
        if content.trim().is_empty() {
            let mut resolved_blocks: Vec<&RawContentBlock> = Vec::new();
            if let Some(ref block_refs) = m.blocks {
                for br in block_refs {
                    match br {
                        RawCherryBlockRef::Id(bid) => {
                            if let Some(&idx) = block_index.by_id.get(bid)
                                && let Some(block) = block_index.blocks.get(idx)
                            {
                                resolved_blocks.push(block);
                            }
                        }
                        RawCherryBlockRef::Inline(block) => resolved_blocks.push(block),
                        RawCherryBlockRef::Ignored => {}
                    }
                }
            }
            if resolved_blocks.is_empty()
                && let Some(mid) = msg_id.as_deref()
                && let Some(indices) = block_index.by_msg.get(mid)
            {
                for &idx in indices {
                    if let Some(block) = block_index.blocks.get(idx) {
                        resolved_blocks.push(block);
                    }
                }
            }
            if !resolved_blocks.is_empty() {
                let (b_text, b_reasoning) = extract_blocks_content_and_reasoning(resolved_blocks);
                if !b_text.trim().is_empty() {
                    content = b_text;
                }
                if reasoning.is_none() {
                    reasoning = b_reasoning;
                }
            }
        }

        let model_id = if role == Role::Assistant {
            m.model.0.or_else(|| {
                first_trimmed_non_empty([m.model_id_camel.as_deref(), m.model_id.as_deref()])
            })
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        let created_at = m.created_at_camel.0.or(m.created_at.0).or(m.timestamp.0);

        out.push(ParsedMessage {
            source_id: msg_id,
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at,
            attachments: Vec::new(),
        });
    }
    out
}

fn convert_cherry_topic(
    topic: RawCherryTopic,
    extra_msgs: Option<Vec<OptionObject<RawCherryMessage>>>,
    block_index: &CherryBlockIndex,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> ParsedConversation {
    let source_id = first_trimmed_non_empty([
        topic.id.as_deref(),
        topic.topic_id.as_deref(),
        topic.uuid.as_deref(),
    ]);
    let title =
        first_trimmed_non_empty([topic.name.as_deref(), topic.title.as_deref()]).or_else(|| {
            source_id
                .as_deref()
                .and_then(|id| ls_topic_names.get(id).cloned())
        });
    let created_at = topic.created_at_camel.0.or(topic.created_at.0);
    let updated_at = topic.updated_at_camel.0.or(topic.updated_at.0);

    let embedded = topic.messages.unwrap_or_default();
    let combined = if !embedded.is_empty() {
        embedded
    } else {
        extra_msgs.unwrap_or_default()
    };

    let parsed_msgs = convert_cherry_messages(combined, block_index, report);
    ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
    }
}

fn stream_cherry_studio<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    struct FlatTopicsSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        ls_topic_names: &'a HashMap<String, String>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for FlatTopicsSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct ArrVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                ls_topic_names: &'a HashMap<String, String>,
                streamed: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for ArrVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Cherry Studio topics/conversations array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    let empty_blocks = CherryBlockIndex::default();
                    while let Some(item) = seq.next_element::<OptionObject<RawCherryTopic>>()? {
                        match item.0 {
                            Some(topic) => {
                                let conv = convert_cherry_topic(
                                    topic,
                                    None,
                                    &empty_blocks,
                                    self.ls_topic_names,
                                    &mut self.persister.report,
                                );
                                if let Err(e) = self.persister.push_parsed(conv) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            None => {
                                self.persister.record_skipped(Some(
                                    "skipped malformed Cherry Studio topic entry".to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(())
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                    d.deserialize_any(self)
                }
            }
            deserializer.deserialize_any(ArrVisitor {
                persister: self.persister,
                ls_topic_names: self.ls_topic_names,
                streamed: self.streamed,
                error: self.error,
            })
        }
    }

    struct CherryRootSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for CherryRootSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Cherry Studio export JSON object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    let mut ls_topic_names: HashMap<String, String> = HashMap::new();
                    let mut idb_primary: Option<RawCherryIndexedDb> = None;
                    let mut idb_fallback: Option<RawCherryIndexedDb> = None;
                    let mut streamed_flat = false;

                    while let Some(key) = map.next_key::<String>()? {
                        match key.as_str() {
                            "localStorage" => {
                                if let Some(ls) =
                                    map.next_value::<OptionObject<RawCherryLocalStorage>>()?.0
                                {
                                    ls_topic_names = extract_cherry_localstorage_topic_names(&ls);
                                }
                            }
                            "indexedDB" => {
                                if let Some(idb) =
                                    map.next_value::<OptionObject<RawCherryIndexedDb>>()?.0
                                {
                                    idb_primary = Some(idb);
                                }
                            }
                            "indexeddb" if idb_primary.is_none() => {
                                if let Some(idb) =
                                    map.next_value::<OptionObject<RawCherryIndexedDb>>()?.0
                                {
                                    idb_fallback = Some(idb);
                                }
                            }
                            "topics" | "conversations"
                                if idb_primary.is_none()
                                    && idb_fallback.is_none()
                                    && !streamed_flat =>
                            {
                                map.next_value_seed(FlatTopicsSeed {
                                    persister: self.persister,
                                    ls_topic_names: &ls_topic_names,
                                    streamed: &mut streamed_flat,
                                    error: self.error,
                                })?;
                            }
                            _ => {
                                let _ = map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }

                    if let Some(mut idb) = idb_primary.or(idb_fallback) {
                        let mut handled_topics: HashSet<String> = HashSet::new();
                        for item in idb.topics.0 {
                            match item.0 {
                                Some(topic) => {
                                    let tid = first_trimmed_non_empty([
                                        topic.id.as_deref(),
                                        topic.topic_id.as_deref(),
                                    ]);
                                    let extra_msgs = tid
                                        .as_deref()
                                        .and_then(|id| idb.messages.by_topic.remove(id));
                                    if let Some(ref id) = tid {
                                        handled_topics.insert(id.clone());
                                    }
                                    let conv = convert_cherry_topic(
                                        topic,
                                        extra_msgs,
                                        &idb.message_blocks,
                                        &ls_topic_names,
                                        &mut self.persister.report,
                                    );
                                    if let Err(e) = self.persister.push_parsed(conv) {
                                        *self.error = Some(e);
                                        return Err(de::Error::custom("import aborted"));
                                    }
                                }
                                None => {
                                    self.persister.record_skipped(Some(
                                        "skipped malformed Cherry Studio topic entry".to_owned(),
                                    ));
                                }
                            }
                        }

                        for tid in idb.messages.topic_order {
                            if handled_topics.contains(&tid) {
                                continue;
                            }
                            if let Some(msgs) = idb.messages.by_topic.remove(&tid) {
                                let parsed_msgs = convert_cherry_messages(
                                    msgs,
                                    &idb.message_blocks,
                                    &mut self.persister.report,
                                );
                                let title = ls_topic_names.get(&tid).cloned();
                                let conv = ParsedConversation {
                                    source_id: Some(tid),
                                    title,
                                    created_at: None,
                                    updated_at: None,
                                    body: ParsedBody::Linear(parsed_msgs),
                                };
                                if let Err(e) = self.persister.push_parsed(conv) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                        }
                        return Ok(());
                    }

                    if !streamed_flat {
                        *self.error = Some(StoreError::Import(
                            "Cherry Studio export missing `indexedDB`, `topics`, or `conversations`"
                                .to_owned(),
                        ));
                        return Err(de::Error::custom("missing cherry studio root keys"));
                    }
                    Ok(())
                }

                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Cherry Studio export must be a JSON object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
            }

            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                error: self.error,
            })
        }
    }

    let mut error: Option<StoreError> = None;
    let res = CherryRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Parser 3: Chatbox (`chat-sessions`) — streaming typed deserialization
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawChatboxSession {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "updatedAt")]
    updated_at_camel: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawChatboxMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawChatboxMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, rename = "contentParts")]
    content_parts: Option<RawContent>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(
        default,
        rename = "reasoningContent",
        deserialize_with = "de_lenient_opt_string"
    )]
    reasoning_content_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
}

fn process_chatbox_session(
    session: RawChatboxSession,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    let source_id = first_trimmed_non_empty([session.id.as_deref(), session.uuid.as_deref()]);
    let title = first_trimmed_non_empty([session.name.as_deref(), session.title.as_deref()]);
    let created_at = session.created_at_camel.0.or(session.created_at.0);
    let updated_at = session.updated_at_camel.0.or(session.updated_at.0);

    let Some(raw_msgs) = session.messages else {
        persister.record_skipped(Some(
            "skipped Chatbox session missing messages array".to_owned(),
        ));
        return Ok(());
    };

    let mut parsed_msgs = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(m) = rm.0 else {
            persister.push_warning("skipped malformed message in Chatbox session");
            continue;
        };
        let role_raw = m.role.as_deref().unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            persister.push_warning(format!(
                "skipped Chatbox message with unknown role {role_raw:?}"
            ));
            continue;
        };

        let (mut content, mut reasoning) = if let Some(parts) = m.content_parts {
            let (mut c, r) = parts.into_content_and_reasoning();
            if c.trim().is_empty()
                && let Some(plain) = m.content.and_then(RawContent::into_plain_string)
            {
                c = plain;
            }
            (c, r)
        } else if let Some(raw_content) = m.content {
            raw_content.into_content_and_reasoning()
        } else {
            (String::new(), None)
        };

        if content.trim().is_empty() {
            // Preserve empty content so `materialize_conversation` filters it out consistently.
            content.clear();
        }
        if reasoning.is_none() {
            reasoning = first_trimmed_non_empty([
                m.reasoning_content_camel.as_deref(),
                m.reasoning_content.as_deref(),
                m.reasoning.as_deref(),
            ]);
        }

        let model_id = if role == Role::Assistant {
            m.model.0
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        let msg_time = m.timestamp.0.or(m.created_at_camel.0).or(m.created_at.0);

        parsed_msgs.push(ParsedMessage {
            source_id: first_trimmed_non_empty([m.id.as_deref(), m.uuid.as_deref()]),
            role,
            content,
            reasoning,
            model_id,
            provider_id,
            created_at: msg_time,
            attachments: Vec::new(),
        });
    }

    persister.push_parsed(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
    })
}

fn stream_chatbox_sessions<'de, A: SeqAccess<'de>>(
    mut seq: A,
    persister: &mut BatchPersister<'_>,
    error: &mut Option<StoreError>,
) -> Result<(), A::Error> {
    while let Some(item) = seq.next_element::<OptionObject<RawChatboxSession>>()? {
        match item.0 {
            Some(session) => {
                if let Err(e) = process_chatbox_session(session, persister) {
                    *error = Some(e);
                    return Err(de::Error::custom("import aborted"));
                }
            }
            None => {
                persister
                    .record_skipped(Some("skipped malformed Chatbox session entry".to_owned()));
            }
        }
    }
    Ok(())
}

fn stream_chatbox<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    struct SessionsArraySeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        streamed: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for SessionsArraySeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct ArrVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                streamed: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for ArrVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Chatbox chat-sessions array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    *self.streamed = true;
                    stream_chatbox_sessions(seq, self.persister, self.error)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    Ok(())
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    Ok(())
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    Ok(())
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    Ok(())
                }
                fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<(), D2::Error> {
                    d.deserialize_any(self)
                }
            }
            deserializer.deserialize_any(ArrVisitor {
                persister: self.persister,
                streamed: self.streamed,
                error: self.error,
            })
        }
    }

    struct ChatboxRootSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ChatboxRootSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Chatbox JSON object or array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<(), A::Error> {
                    stream_chatbox_sessions(seq, self.persister, self.error)
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                    // Intentionally skip any `settings` section via `IgnoredAny` so API keys
                    // are never allocated or read.
                    let mut streamed = false;
                    while let Some(key) = map.next_key::<String>()? {
                        if !streamed && (key == "chat-sessions" || key == "chatSessions") {
                            map.next_value_seed(SessionsArraySeed {
                                persister: self.persister,
                                streamed: &mut streamed,
                                error: self.error,
                            })?;
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    if !streamed {
                        *self.error = Some(StoreError::Import(
                            "Chatbox export missing `chat-sessions` array".to_owned(),
                        ));
                        return Err(de::Error::custom("missing chat-sessions"));
                    }
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Chatbox export must be a JSON object or array".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
            }
            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                error: self.error,
            })
        }
    }

    let mut error: Option<StoreError> = None;
    let res = ChatboxRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Parser 4: Open WebUI (streaming typed deserialization + branch tree)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawOpenWebUiEntry {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    chat: OptionObject<RawOpenWebUiChat>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    models: Option<Vec<RawModelName>>,
    #[serde(default)]
    history: OptionObject<RawOpenWebUiHistory>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawOpenWebUiMessage>>>,
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiChat {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default)]
    updated_at: RawTimestamp,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    models: Option<Vec<RawModelName>>,
    #[serde(default)]
    history: OptionObject<RawOpenWebUiHistory>,
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawOpenWebUiMessage>>>,
}

#[derive(Default)]
struct OpenWebUiHistoryMap(Option<Vec<(String, OptionObject<RawOpenWebUiMessage>)>>);

impl<'de> Deserialize<'de> for OpenWebUiHistoryMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = OpenWebUiHistoryMap;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an optional Open WebUI history.messages map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some((k, v)) =
                    map.next_entry::<String, OptionObject<RawOpenWebUiMessage>>()?
                {
                    entries.push((k, v));
                }
                Ok(OpenWebUiHistoryMap(Some(entries)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OpenWebUiHistoryMap(None))
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }
        deserializer.deserialize_any(MapVisitor)
    }
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiHistory {
    #[serde(
        default,
        rename = "currentId",
        deserialize_with = "de_lenient_opt_string"
    )]
    current_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    current_id: Option<String>,
    #[serde(default)]
    messages: OpenWebUiHistoryMap,
}

#[derive(Deserialize, Default)]
struct RawOpenWebUiMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(
        default,
        rename = "parentId",
        deserialize_with = "de_lenient_opt_string"
    )]
    parent_id_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    parent_id: Option<String>,
    #[serde(
        default,
        rename = "childrenIds",
        deserialize_with = "de_lenient_opt_string_vec"
    )]
    children_ids_camel: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string_vec")]
    children_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(
        default,
        rename = "modelName",
        deserialize_with = "de_lenient_opt_string"
    )]
    model_name_camel: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    model_name: Option<String>,
    #[serde(default)]
    timestamp: RawTimestamp,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
}

fn convert_open_webui_message(
    m: RawOpenWebUiMessage,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = m.role.as_deref().unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Open WebUI message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) = m.content.map_or_else(
        || (String::new(), None),
        RawContent::into_content_and_reasoning,
    );
    if reasoning.is_none() {
        reasoning = first_trimmed_non_empty([
            m.reasoning.as_deref(),
            m.reasoning_content.as_deref(),
            m.thinking.as_deref(),
        ]);
    }

    let model_id = if role == Role::Assistant {
        m.model
            .0
            .or_else(|| {
                first_trimmed_non_empty([m.model_name_camel.as_deref(), m.model_name.as_deref()])
            })
            .or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = m.timestamp.0.or(m.created_at.0).or(m.created_at_camel.0);

    Some(ParsedMessage {
        source_id: first_trimmed_non_empty([m.id.as_deref()]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}

fn process_open_webui_entry(
    entry: RawOpenWebUiEntry,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    let (source_id, title, created_at, updated_at, models, history, flat_messages) =
        if let Some(chat) = entry.chat.0 {
            (
                first_trimmed_non_empty([entry.id.as_deref(), chat.id.as_deref()]),
                first_trimmed_non_empty([entry.title.as_deref(), chat.title.as_deref()]),
                entry
                    .created_at
                    .0
                    .or(chat.timestamp.0)
                    .or(chat.created_at.0),
                entry.updated_at.0.or(chat.updated_at.0),
                chat.models,
                chat.history.0,
                chat.messages,
            )
        } else {
            (
                first_trimmed_non_empty([entry.id.as_deref()]),
                first_trimmed_non_empty([entry.title.as_deref()]),
                entry.created_at.0.or(entry.timestamp.0),
                entry.updated_at.0,
                entry.models,
                entry.history.0,
                entry.messages,
            )
        };

    let default_model = models
        .and_then(|arr| arr.into_iter().next())
        .and_then(|m| m.0);

    // Prefer `chat.history.messages` map so branching trees are preserved.
    if let Some(history) = history
        && let Some(msg_map) = history.messages.0
        && !msg_map.is_empty()
    {
        let active_leaf = first_trimmed_non_empty([
            history.current_id_camel.as_deref(),
            history.current_id.as_deref(),
        ]);
        let mut nodes = Vec::with_capacity(msg_map.len());
        for (map_key, mval) in msg_map {
            let Some(m) = mval.0 else {
                persister.push_warning("skipped malformed Open WebUI history node");
                continue;
            };
            let node_id = first_trimmed_non_empty([m.id.as_deref()]).unwrap_or(map_key);
            let parent_id =
                first_trimmed_non_empty([m.parent_id_camel.as_deref(), m.parent_id.as_deref()]);
            let children_order = m
                .children_ids_camel
                .clone()
                .or_else(|| m.children_ids.clone())
                .unwrap_or_default();

            let parsed_msg =
                convert_open_webui_message(m, default_model.as_deref(), &mut persister.report);
            nodes.push(ParsedGraphNode {
                source_id: node_id,
                parent_source_id: parent_id,
                children_order,
                message: parsed_msg,
            });
        }

        return persister.push_parsed(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Graph {
                nodes,
                active_leaf_source_id: active_leaf,
            },
        });
    }

    // Fall back to flat `chat.messages` array.
    if let Some(raw_msgs) = flat_messages {
        let mut linear = Vec::with_capacity(raw_msgs.len());
        for rm in raw_msgs {
            let Some(m) = rm.0 else {
                persister.push_warning("skipped malformed Open WebUI message");
                continue;
            };
            if let Some(pm) =
                convert_open_webui_message(m, default_model.as_deref(), &mut persister.report)
            {
                linear.push(pm);
            }
        }
        return persister.push_parsed(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(linear),
        });
    }

    persister.record_skipped(Some(
        "skipped Open WebUI entry with neither history nor messages".to_owned(),
    ));
    Ok(())
}

fn stream_open_webui<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    struct OpenWebUiRootSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for OpenWebUiRootSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an Open WebUI JSON array or object")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    while let Some(item) = seq.next_element::<OptionObject<RawOpenWebUiEntry>>()? {
                        match item.0 {
                            Some(entry) => {
                                if let Err(e) = process_open_webui_entry(entry, self.persister) {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            None => {
                                self.persister.record_skipped(Some(
                                    "skipped non-object entry in Open WebUI export".to_owned(),
                                ));
                            }
                        }
                    }
                    Ok(())
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
                    let entry =
                        RawOpenWebUiEntry::deserialize(de::value::MapAccessDeserializer::new(map))?;
                    if let Err(e) = process_open_webui_entry(entry, self.persister) {
                        *self.error = Some(e);
                        return Err(de::Error::custom("import aborted"));
                    }
                    Ok(())
                }
                fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_none<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
                fn visit_unit<E: de::Error>(self) -> Result<(), E> {
                    *self.error = Some(StoreError::Import(
                        "Open WebUI export must be a JSON array or object".to_owned(),
                    ));
                    Err(de::Error::custom("invalid root type"))
                }
            }
            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                error: self.error,
            })
        }
    }

    let mut error: Option<StoreError> = None;
    let res = OpenWebUiRootSeed {
        persister,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    res.map_err(|e| StoreError::Import(format!("invalid Open WebUI export JSON: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("invalid Open WebUI export JSON: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Parser 5: Shale Native JSON (`export_conversation_json` round-trip)
// ---------------------------------------------------------------------------

fn native_tree_to_parsed(tree: ConversationTree) -> ParsedConversation {
    ParsedConversation {
        source_id: Some(tree.conversation().id.to_string()),
        title: Some(tree.conversation().title.clone()),
        created_at: Some(tree.conversation().created_at),
        updated_at: Some(tree.conversation().updated_at),
        body: ParsedBody::NativeTree(tree),
    }
}

/// Lenient per-element deserializer for bulk Shale JSON arrays that validates
/// header fields early and skips invalid or unsupported-version entries without
/// buffering a full-file `serde_json::Value` DOM or re-serializing to `String`.
struct RawShaleExportEntry(Result<ConversationTree, String>);

impl<'de> Deserialize<'de> for RawShaleExportEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;

        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = RawShaleExportEntry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Shale JSON export object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut format: Option<String> = None;
                let mut version: Option<u32> = None;
                let mut conversation: Option<Conversation> = None;
                let mut messages: Option<Vec<Message>> = None;
                let mut invalid_reason: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    if invalid_reason.is_some() {
                        let _ = map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                    match key.as_str() {
                        "format" => {
                            let val = map.next_value::<LenientOptString>()?.0;
                            match val {
                                Some(f) => {
                                    if f != EXPORT_FORMAT {
                                        invalid_reason =
                                            Some(format!("unrecognised export format {f:?}"));
                                    } else {
                                        format = Some(f);
                                    }
                                }
                                None => {
                                    invalid_reason =
                                        Some("missing or non-string `format` field".to_owned());
                                }
                            }
                        }
                        "version" => {
                            let val = map.next_value::<LenientOptU64>()?.0;
                            match val.and_then(|v| u32::try_from(v).ok()) {
                                Some(v) => {
                                    if let Err(err) = validate_export_header(EXPORT_FORMAT, v) {
                                        invalid_reason = Some(err.to_string());
                                    } else {
                                        version = Some(v);
                                    }
                                }
                                None => {
                                    invalid_reason =
                                        Some("missing or invalid `version` field".to_owned());
                                }
                            }
                        }
                        "conversation" => {
                            conversation = Some(map.next_value::<Conversation>()?);
                        }
                        "messages" => {
                            messages = Some(map.next_value::<Vec<Message>>()?);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                if let Some(reason) = invalid_reason {
                    return Ok(RawShaleExportEntry(Err(reason)));
                }
                let Some(format) = format else {
                    return Ok(RawShaleExportEntry(
                        Err("missing `format` field".to_owned()),
                    ));
                };
                let Some(version) = version else {
                    return Ok(RawShaleExportEntry(Err(
                        "missing `version` field".to_owned()
                    )));
                };
                let Some(conversation) = conversation else {
                    return Ok(RawShaleExportEntry(Err(
                        "missing `conversation` field".to_owned()
                    )));
                };
                let Some(messages) = messages else {
                    return Ok(RawShaleExportEntry(Err(
                        "missing `messages` field".to_owned()
                    )));
                };

                let export = JsonExportOwned {
                    format,
                    version,
                    conversation,
                    messages,
                };
                match export.into_tree() {
                    Ok(tree) => Ok(RawShaleExportEntry(Ok(tree))),
                    Err(err) => Ok(RawShaleExportEntry(Err(err.to_string()))),
                }
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RawShaleExportEntry(Err(
                    "expected Shale JSON export object".to_owned(),
                )))
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Self::Value, D2::Error> {
                d.deserialize_any(self)
            }
        }

        deserializer.deserialize_any(EntryVisitor)
    }
}

fn stream_shale_json<'de, R: serde_json::de::Read<'de>>(
    de: &mut serde_json::Deserializer<R>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    struct ShaleRootSeed<'a, 's> {
        persister: &'a mut BatchPersister<'s>,
        is_array: &'a mut bool,
        error: &'a mut Option<StoreError>,
    }

    impl<'de> DeserializeSeed<'de> for ShaleRootSeed<'_, '_> {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            struct RootVisitor<'a, 's> {
                persister: &'a mut BatchPersister<'s>,
                is_array: &'a mut bool,
                error: &'a mut Option<StoreError>,
            }
            impl<'de> Visitor<'de> for RootVisitor<'_, '_> {
                type Value = ();
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a Shale JSON export object or array")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
                    *self.is_array = true;
                    while let Some(entry) = seq.next_element::<RawShaleExportEntry>()? {
                        match entry.0 {
                            Ok(tree) => {
                                if let Err(e) =
                                    self.persister.push_parsed(native_tree_to_parsed(tree))
                                {
                                    *self.error = Some(e);
                                    return Err(de::Error::custom("import aborted"));
                                }
                            }
                            Err(reason) => {
                                self.persister.record_skipped(Some(format!(
                                    "skipped invalid Shale JSON entry: {reason}"
                                )));
                            }
                        }
                    }
                    Ok(())
                }
                fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
                    let export =
                        JsonExportOwned::deserialize(de::value::MapAccessDeserializer::new(map))?;
                    match export.into_tree() {
                        Ok(tree) => {
                            if let Err(e) = self.persister.push_parsed(native_tree_to_parsed(tree))
                            {
                                *self.error = Some(e);
                                return Err(de::Error::custom("import aborted"));
                            }
                            Ok(())
                        }
                        Err(e) => {
                            *self.error = Some(e);
                            Err(de::Error::custom("invalid shale export"))
                        }
                    }
                }
            }
            deserializer.deserialize_any(RootVisitor {
                persister: self.persister,
                is_array: self.is_array,
                error: self.error,
            })
        }
    }

    let mut is_array = false;
    let mut error: Option<StoreError> = None;
    let res = ShaleRootSeed {
        persister,
        is_array: &mut is_array,
        error: &mut error,
    }
    .deserialize(&mut *de);
    if let Some(err) = error {
        return Err(err);
    }
    let label = if is_array {
        "invalid Shale JSON array"
    } else {
        "invalid Shale JSON export"
    };
    res.map_err(|e| StoreError::Import(format!("{label}: {e}")))?;
    de.end()
        .map_err(|e| StoreError::Import(format!("{label}: {e}")))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Parser 6: Markdown (`# Title` + `## User` / `## Assistant` / `**User:**` ...)
// ---------------------------------------------------------------------------

struct MarkdownTurnHeader {
    role: Role,
    model_id: Option<String>,
    inline_text: Option<String>,
}

fn update_fence_state(line: &str, active_fence: &mut Option<(char, usize)>) -> bool {
    let trimmed = trim_up_to_3_spaces(line);
    if let Some((fence_ch, min_len)) = *active_fence {
        let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
        if count >= min_len && trimmed[count * fence_ch.len_utf8()..].trim().is_empty() {
            *active_fence = None;
            return true;
        }
        return false;
    }
    let first = match trimmed.chars().next() {
        Some(c @ ('`' | '~')) => c,
        _ => return false,
    };
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        let info = &trimmed[count * first.len_utf8()..];
        if first == '`' && info.contains('`') {
            return false;
        }
        *active_fence = Some((first, count));
        return true;
    }
    false
}

fn trim_up_to_3_spaces(line: &str) -> &str {
    let mut s = line;
    for _ in 0..3 {
        if let Some(rest) = s.strip_prefix(' ') {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn parse_markdown_turn_header(line: &str) -> Option<MarkdownTurnHeader> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Form 1: ATX heading `## Role ...` or `### Role ...`
    if let Some(rest) = trimmed
        .strip_prefix("### ")
        .or_else(|| trimmed.strip_prefix("## "))
    {
        let heading = rest.trim().trim_end_matches('#').trim();
        return parse_role_and_model_label(heading).map(|(role, model_id)| MarkdownTurnHeader {
            role,
            model_id,
            inline_text: None,
        });
    }

    // Form 2: Bold speaker prefix `**User:** text`, `**User**: text`, `**Assistant (gpt-4o):** text`
    if let Some(after_open) = trimmed.strip_prefix("**")
        && let Some(close_idx) = after_open.find("**")
    {
        let inside = after_open[..close_idx].trim();
        let after_close = &after_open[close_idx + 2..];
        let (label, remainder) = if let Some(stripped) = inside.strip_suffix(':') {
            (stripped.trim(), after_close.trim())
        } else {
            let stripped = after_close.trim_start().strip_prefix(':')?;
            (inside, stripped.trim())
        };

        if let Some((role, model_id)) = parse_role_and_model_label(label) {
            let inline = (!remainder.is_empty()).then(|| remainder.to_owned());
            return Some(MarkdownTurnHeader {
                role,
                model_id,
                inline_text: inline,
            });
        }
    }

    None
}

fn parse_role_and_model_label(label: &str) -> Option<(Role, Option<String>)> {
    let label = label.trim();
    if label.is_empty() {
        return None;
    }

    // Strip Shale branch suffix (` — branch 2 of 3`) if present.
    let without_branch = label.split(" — branch ").next().unwrap_or(label).trim();

    // Check `Role · model-id` (Shale export format).
    if let Some((role_part, model_part)) = without_branch.split_once('·') {
        let role = parse_role(role_part.trim())?;
        let model = model_part.trim();
        return Some((role, (!model.is_empty()).then(|| model.to_owned())));
    }

    // Check `Role (model-id)` format.
    if let Some(open) = without_branch.find('(')
        && let Some(close) = without_branch.rfind(')')
        && close > open
        && without_branch[close + 1..].trim().is_empty()
    {
        let role_part = without_branch[..open].trim();
        let model_part = without_branch[open + 1..close].trim();
        if let Some(role) = parse_role(role_part) {
            return Some((
                role,
                (!model_part.is_empty()).then(|| model_part.to_owned()),
            ));
        }
    }

    let role = parse_role(without_branch)?;
    Some((role, None))
}

fn extract_leading_reasoning_block(content: &str) -> (String, Option<String>) {
    let trimmed = content.trim();
    let Some(rest) = trimmed.strip_prefix("<details>") else {
        return (trimmed.to_owned(), None);
    };
    let rest_trimmed = rest.trim_start();
    let Some(after_summary) = rest_trimmed.strip_prefix("<summary>Reasoning</summary>") else {
        return (trimmed.to_owned(), None);
    };
    let Some(end_idx) = after_summary.find("</details>") else {
        return (trimmed.to_owned(), None);
    };
    let reasoning = after_summary[..end_idx].trim();
    let remaining = after_summary[end_idx + "</details>".len()..].trim();
    if reasoning.is_empty() || remaining.is_empty() {
        return (trimmed.to_owned(), None);
    }
    (remaining.to_owned(), Some(reasoning.to_owned()))
}

fn is_marked_shale_meta_line(trimmed: &str) -> bool {
    (trimmed.starts_with("<!-- shale:meta") && trimmed.ends_with("-->"))
        || trimmed.ends_with("<!-- shale:meta -->")
}

fn is_legacy_shale_trailer(trimmed: &str) -> bool {
    if trimmed == "_(generation cancelled)_" {
        return true;
    }
    if let Some(inner) = trimmed
        .strip_prefix("_(generation failed: ")
        .and_then(|s| s.strip_suffix(")_"))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Attachments: ")
        .and_then(|s| s.strip_suffix('_'))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Model: ")
        .and_then(|s| s.strip_suffix('_'))
    {
        return !inner.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Tool call: `")
        .and_then(|s| s.strip_suffix("`_"))
        && let Some((tool_name, server_id)) = inner.split_once("` on `")
    {
        return !tool_name.trim().is_empty() && !server_id.trim().is_empty();
    }
    if let Some(inner) = trimmed
        .strip_prefix("_Tokens: ")
        .and_then(|s| s.strip_suffix(" out_"))
        && let Some((in_toks, out_toks)) = inner.split_once(" in / ")
    {
        return !in_toks.is_empty()
            && !out_toks.is_empty()
            && in_toks.bytes().all(|b| b.is_ascii_digit())
            && out_toks.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Returns the prefix length of `lines` after stripping trailing Shale export
/// metadata blocks (and, for legacy exports without a v2 marker, unmarked
/// trailing Shale metadata lines outside fenced code blocks).
fn strip_shale_export_trailers(lines: &[(String, bool)], has_v2_marker: bool) -> usize {
    let mut end = lines.len();

    let trim_trailing_blanks = |end: &mut usize| {
        while *end > 0 {
            let (ref line, in_fence) = lines[*end - 1];
            if !in_fence && line.trim().is_empty() {
                *end -= 1;
            } else {
                break;
            }
        }
    };

    trim_trailing_blanks(&mut end);

    let mut stripped_marked = false;
    loop {
        if end == 0 {
            return 0;
        }
        let (ref last_line, in_fence) = lines[end - 1];
        if in_fence {
            break;
        }
        let trimmed = last_line.trim();
        if trimmed == MARKDOWN_META_END {
            let mut found_start = None;
            let mut idx = end - 1;
            while idx > 0 {
                idx -= 1;
                let (ref candidate, cand_in_fence) = lines[idx];
                if !cand_in_fence && candidate.trim() == MARKDOWN_META_START {
                    found_start = Some(idx);
                    break;
                }
            }
            if let Some(start_idx) = found_start {
                end = start_idx;
                stripped_marked = true;
                trim_trailing_blanks(&mut end);
                continue;
            }
            break;
        }
        if is_marked_shale_meta_line(trimmed) {
            end -= 1;
            stripped_marked = true;
            trim_trailing_blanks(&mut end);
            continue;
        }
        break;
    }

    if has_v2_marker || stripped_marked {
        return end;
    }

    while end > 0 {
        let (ref last_line, in_fence) = lines[end - 1];
        if in_fence {
            break;
        }
        if is_legacy_shale_trailer(last_line.trim()) {
            end -= 1;
            trim_trailing_blanks(&mut end);
        } else {
            break;
        }
    }

    end
}

fn parse_markdown(
    text: &str,
    default_title: Option<&str>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let mut title: Option<String> = None;
    let mut created_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut has_v2_marker = false;
    let mut active_fence: Option<(char, usize)> = None;

    let mut messages: Vec<ParsedMessage> = Vec::new();
    let mut current_role: Option<Role> = None;
    let mut current_model: Option<String> = None;
    let mut current_lines: Vec<(String, bool)> = Vec::new();

    let flush_turn = |role_slot: &mut Option<Role>,
                      model_slot: &mut Option<String>,
                      lines: &mut Vec<(String, bool)>,
                      has_v2_marker: bool,
                      out: &mut Vec<ParsedMessage>| {
        let Some(role) = role_slot.take() else {
            lines.clear();
            *model_slot = None;
            return;
        };
        let model_id = model_slot.take();
        let kept_len = strip_shale_export_trailers(lines, has_v2_marker);
        let raw_body = lines[..kept_len]
            .iter()
            .map(|(line, _)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        lines.clear();
        let trimmed = raw_body.trim();
        if trimmed.is_empty() {
            return;
        }
        let (content, reasoning) = if role == Role::Assistant {
            extract_leading_reasoning_block(trimmed)
        } else {
            (trimmed.to_owned(), None)
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        out.push(ParsedMessage {
            source_id: None,
            role,
            content,
            reasoning,
            model_id: (role == Role::Assistant).then_some(model_id).flatten(),
            provider_id,
            created_at: None,
            attachments: Vec::new(),
        });
    };

    for line in text.lines() {
        let was_in_fence = active_fence.is_some();
        let fence_toggled = update_fence_state(line, &mut active_fence);

        if was_in_fence || fence_toggled {
            if current_role.is_some() {
                current_lines.push((line.to_owned(), true));
            }
            continue;
        }

        // Before the first turn, inspect `# Title` and optional Shale metadata lines.
        if current_role.is_none() {
            let trimmed = line.trim();
            if trimmed == MARKDOWN_EXPORT_MARKER {
                has_v2_marker = true;
                continue;
            }
            if title.is_none()
                && let Some(h1) = trimmed.strip_prefix("# ")
                && !h1.starts_with('#')
            {
                let t = h1.trim();
                if !t.is_empty() {
                    title = Some(t.to_owned());
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("- **Created:**") {
                if created_at.is_none() {
                    created_at = parse_timestamp_str(rest);
                }
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("- **Updated:**") {
                if updated_at.is_none() {
                    updated_at = parse_timestamp_str(rest);
                }
                continue;
            }
        }

        if let Some(header) = parse_markdown_turn_header(line) {
            flush_turn(
                &mut current_role,
                &mut current_model,
                &mut current_lines,
                has_v2_marker,
                &mut messages,
            );
            current_role = Some(header.role);
            current_model = header.model_id;
            if let Some(inline) = header.inline_text {
                current_lines.push((inline, false));
            }
            continue;
        }

        if current_role.is_some() {
            current_lines.push((line.to_owned(), false));
        }
    }

    flush_turn(
        &mut current_role,
        &mut current_model,
        &mut current_lines,
        has_v2_marker,
        &mut messages,
    );

    if messages.is_empty() {
        return Err(StoreError::Import(
            "Markdown input contained no recognizable conversation turns".to_owned(),
        ));
    }

    let final_title = title.or_else(|| {
        default_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });

    if final_title.is_none() {
        report
            .push_warning("Markdown transcript had no `# Title`; derived title from first message");
    }

    Ok(vec![ParsedConversation {
        source_id: None,
        title: final_title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(messages),
    }])
}

// ---------------------------------------------------------------------------
// Parser 7: JSONL (turn-per-line and OpenAI fine-tuning `{ messages: [...] }`)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct RawJsonlMessage {
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default)]
    text: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

#[derive(Deserialize, Default)]
struct RawJsonlLine {
    #[serde(default, deserialize_with = "de_lenient_opt_vec")]
    messages: Option<Vec<OptionObject<RawJsonlMessage>>>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    uuid: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    session_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    chat_id: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    title: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    name: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    conversation_title: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    role: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    sender: Option<String>,
    #[serde(default)]
    content: Option<RawContent>,
    #[serde(default)]
    text: Option<RawContent>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "de_lenient_opt_string")]
    thinking: Option<String>,
    #[serde(default)]
    model: RawModelName,
    #[serde(default)]
    created_at: RawTimestamp,
    #[serde(default, rename = "createdAt")]
    created_at_camel: RawTimestamp,
    #[serde(default)]
    timestamp: RawTimestamp,
}

fn convert_jsonl_message(
    msg: RawJsonlMessage,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = msg.role.as_deref().or(msg.sender.as_deref()).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped JSONL message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) = msg.content.or(msg.text).map_or_else(
        || (String::new(), None),
        RawContent::into_content_and_reasoning,
    );
    if reasoning.is_none() {
        reasoning = first_trimmed_non_empty([
            msg.reasoning.as_deref(),
            msg.reasoning_content.as_deref(),
            msg.thinking.as_deref(),
        ]);
    }
    if content.trim().is_empty() {
        report.push_warning("skipped JSONL message with empty content");
        return None;
    }

    let model_id = if role == Role::Assistant {
        msg.model.0.or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = msg
        .created_at
        .0
        .or(msg.created_at_camel.0)
        .or(msg.timestamp.0);

    Some(ParsedMessage {
        source_id: first_trimmed_non_empty([msg.id.as_deref(), msg.uuid.as_deref()]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}

fn stream_jsonl<R: BufRead>(
    mut reader: R,
    default_title: Option<&str>,
    persister: &mut BatchPersister<'_>,
) -> StoreResult<()> {
    let mut grouped_order: Vec<String> = Vec::new();
    let mut grouped_msgs: HashMap<String, (Option<String>, Vec<ParsedMessage>)> = HashMap::new();
    let mut ungrouped_msgs: Vec<ParsedMessage> = Vec::new();
    let mut buffered_turn_messages: usize = 0;
    let mut valid_lines: usize = 0;
    let mut parse_errors: usize = 0;

    let mut line_buf = String::new();
    let mut line_idx: usize = 0;
    loop {
        line_buf.clear();
        let read = reader.read_line(&mut line_buf)?;
        if read == 0 {
            break;
        }
        let current_line_no = line_idx + 1;
        line_idx += 1;
        let line = line_buf.trim();
        if line.is_empty() {
            continue;
        }

        let parsed_line: OptionObject<RawJsonlLine> = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                parse_errors += 1;
                persister.record_skipped(Some(format!(
                    "skipped malformed JSONL line {current_line_no}: {err}"
                )));
                continue;
            }
        };
        let Some(obj) = parsed_line.0 else {
            parse_errors += 1;
            persister.record_skipped(Some(format!(
                "skipped non-object JSONL line {current_line_no}"
            )));
            continue;
        };

        // Shape A: OpenAI fine-tuning record `{ "messages": [ { "role": ..., "content": ... } ] }`
        if let Some(arr) = obj.messages {
            let record_model = obj.model.0;
            let record_time = obj
                .created_at
                .0
                .or(obj.created_at_camel.0)
                .or(obj.timestamp.0);
            let mut msgs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(mo) = item.0
                    && let Some(pm) =
                        convert_jsonl_message(mo, record_model.as_deref(), &mut persister.report)
                {
                    msgs.push(pm);
                }
            }
            valid_lines += 1;
            let source_id = first_trimmed_non_empty([
                obj.id.as_deref(),
                obj.conversation_id.as_deref(),
                obj.uuid.as_deref(),
            ])
            .or_else(|| Some(format!("jsonl-line-{current_line_no}")));
            let title = first_trimmed_non_empty([obj.title.as_deref(), obj.name.as_deref()]);
            persister.push_parsed(ParsedConversation {
                source_id,
                title,
                created_at: record_time,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            })?;
            continue;
        }

        // Shape B: Per-line message `{ "role": ..., "content": ..., "model"?, "created_at"? }`
        let cid = first_trimmed_non_empty([
            obj.conversation_id.as_deref(),
            obj.session_id.as_deref(),
            obj.chat_id.as_deref(),
        ]);
        let conv_title =
            first_trimmed_non_empty([obj.title.as_deref(), obj.conversation_title.as_deref()]);
        let msg = RawJsonlMessage {
            id: obj.id,
            uuid: obj.uuid,
            role: obj.role,
            sender: obj.sender,
            content: obj.content,
            text: obj.text,
            reasoning: obj.reasoning,
            reasoning_content: obj.reasoning_content,
            thinking: obj.thinking,
            model: obj.model,
            created_at: obj.created_at,
            created_at_camel: obj.created_at_camel,
            timestamp: obj.timestamp,
        };
        if let Some(pm) = convert_jsonl_message(msg, None, &mut persister.report) {
            valid_lines += 1;
            buffered_turn_messages = buffered_turn_messages.saturating_add(1);
            if persister
                .cumulative_messages
                .saturating_add(buffered_turn_messages)
                > persister.max_messages
            {
                return Err(StoreError::Import(format!(
                    "import exceeds maximum allowed message count of {}",
                    persister.max_messages
                )));
            }
            if let Some(cid) = cid {
                if !grouped_msgs.contains_key(&cid) {
                    grouped_order.push(cid.clone());
                }
                let entry = grouped_msgs
                    .entry(cid)
                    .or_insert_with(|| (None, Vec::new()));
                if entry.0.is_none() && conv_title.is_some() {
                    entry.0 = conv_title;
                }
                entry.1.push(pm);
            } else {
                ungrouped_msgs.push(pm);
            }
        } else {
            persister.record_skipped(None);
        }
    }

    if valid_lines == 0 {
        return Err(StoreError::Import(format!(
            "JSONL input contained no valid conversation records ({parse_errors} malformed line{})",
            if parse_errors == 1 { "" } else { "s" }
        )));
    }

    for cid in grouped_order {
        if let Some((title, msgs)) = grouped_msgs.remove(&cid) {
            persister.push_parsed(ParsedConversation {
                source_id: Some(cid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            })?;
        }
    }

    if !ungrouped_msgs.is_empty() {
        persister.push_parsed(ParsedConversation {
            source_id: None,
            title: default_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            created_at: None,
            updated_at: None,
            body: ParsedBody::Linear(ungrouped_msgs),
        })?;
    }

    Ok(())
}
