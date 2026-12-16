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
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::OptionalExtension;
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
    EXPORT_FORMAT, MARKDOWN_EXPORT_MARKER, MARKDOWN_META_END, MARKDOWN_META_START,
    parse_conversation_json,
};
use crate::import_chatgpt::import_chatgpt_in_tx;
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
            let bytes = read_bounded(file, max_bytes)?;
            import_bytes(store, &bytes, &options, max_depth, max_messages)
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

// ---------------------------------------------------------------------------
// Format detection (bounded prefix scan)
// ---------------------------------------------------------------------------

/// Pure heuristic format sniffer over UTF-8 JSON, Markdown, and JSONL exports.
///
/// Inspects at most [`FORMAT_SNIFF_PREFIX_BYTES`] bytes so large exports can be
/// classified without allocating or parsing the entire archive.
pub fn detect_import_format(bytes: &[u8]) -> StoreResult<ImportSourceFormat> {
    let bytes = strip_utf8_bom(bytes);
    let trimmed = trim_leading_ws(bytes);
    if trimmed.is_empty() {
        return Err(StoreError::Import("import input is empty".to_owned()));
    }

    let prefix_len = trimmed.len().min(FORMAT_SNIFF_PREFIX_BYTES);
    let prefix_bytes = &trimmed[..prefix_len];
    let prefix = decode_utf8_prefix(prefix_bytes, prefix_len < trimmed.len())?;

    match trimmed.first().copied() {
        Some(b'{') => detect_object_or_jsonl(prefix, trimmed.len() <= FORMAT_SNIFF_PREFIX_BYTES),
        Some(b'[') => detect_array(prefix, trimmed.len() <= FORMAT_SNIFF_PREFIX_BYTES),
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
) -> StoreResult<()> {
    let orig_conv_id = tree.conversation().id;
    let exists = conversation_exists_tx(tx, orig_conv_id)?;
    let needs_remap = if exists {
        if skip_existing {
            report.skipped += 1;
            return Ok(());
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
    Ok(())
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

fn parse_timestamp(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let val = value?;
    match val {
        Value::Null => None,
        Value::String(s) => parse_timestamp_str(s),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                parse_unix_number(i as f64)
            } else if let Some(u) = n.as_u64() {
                parse_unix_number(u as f64)
            } else {
                n.as_f64().and_then(parse_unix_number)
            }
        }
        _ => None,
    }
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

fn extract_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn extract_model_name(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Object(o) => extract_str(o, &["id", "model", "name", "slug"]),
        _ => None,
    }
}

/// Extracts text and optional reasoning from either a plain string or an array
/// of structured content blocks (`text`, `main_text`, `thinking`, `reasoning`).
fn extract_content_and_reasoning(value: Option<&Value>) -> (String, Option<String>) {
    let Some(val) = value else {
        return (String::new(), None);
    };
    match val {
        Value::String(s) => (s.clone(), None),
        Value::Array(parts) => {
            let mut text_parts: Vec<String> = Vec::new();
            let mut reasoning_parts: Vec<String> = Vec::new();
            for part in parts {
                match part {
                    Value::String(s) if !s.is_empty() => text_parts.push(s.clone()),
                    Value::Object(obj) => {
                        let ptype = obj
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("text")
                            .to_ascii_lowercase();
                        match ptype.as_str() {
                            "thinking" | "reasoning" | "thought" => {
                                if let Some(t) = obj
                                    .get("thinking")
                                    .or_else(|| obj.get("text"))
                                    .or_else(|| obj.get("content"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                {
                                    reasoning_parts.push(t.to_owned());
                                }
                            }
                            "text" | "main_text" | "output_text" | "input_text" | "markdown" => {
                                if let Some(t) = obj
                                    .get("text")
                                    .or_else(|| obj.get("content"))
                                    .and_then(Value::as_str)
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
                    _ => {}
                }
            }
            let reasoning = if reasoning_parts.is_empty() {
                None
            } else {
                Some(reasoning_parts.join("\n\n"))
            };
            (text_parts.join("\n"), reasoning)
        }
        Value::Object(obj) => {
            let text = obj
                .get("text")
                .or_else(|| obj.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            (text, None)
        }
        _ => (String::new(), None),
    }
}

// ---------------------------------------------------------------------------
// Parser 1: Claude (`conversations.json`)
// ---------------------------------------------------------------------------

fn parse_claude(text: &str, report: &mut ImportReport) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Claude export JSON: {e}")))?;

    let items: Vec<&Value> = match &root {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(obj) => {
            if let Some(arr) = obj.get("conversations").and_then(Value::as_array) {
                arr.iter().collect()
            } else {
                vec![&root]
            }
        }
        _ => {
            return Err(StoreError::Import(
                "Claude export must be a JSON array or conversation object".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped non-object entry in Claude export");
            continue;
        };

        let source_id = extract_str(obj, &["uuid", "id"]);
        let title = extract_str(obj, &["name", "title"]);
        let created_at = parse_timestamp(obj.get("created_at"));
        let updated_at = parse_timestamp(obj.get("updated_at"));
        let conv_model = extract_model_name(obj.get("model"));

        let Some(raw_msgs) = obj.get("chat_messages").and_then(Value::as_array) else {
            report.skipped += 1;
            report.push_warning("skipped Claude conversation missing chat_messages array");
            continue;
        };

        // Detect whether this Claude conversation carries valid parent_message_uuid links.
        let mut msg_ids: HashSet<String> = HashSet::new();
        for rm in raw_msgs {
            if let Some(id) = rm.as_object().and_then(|m| extract_str(m, &["uuid", "id"])) {
                msg_ids.insert(id);
            }
        }
        let has_tree_links = raw_msgs.iter().any(|rm| {
            rm.as_object()
                .and_then(|m| extract_str(m, &["parent_message_uuid", "parent_id"]))
                .is_some_and(|p| msg_ids.contains(&p))
        });

        let mut parsed_linear: Vec<ParsedMessage> = Vec::new();
        let mut parsed_nodes: Vec<ParsedGraphNode> = Vec::new();
        let mut children_map: HashMap<String, Vec<String>> = HashMap::new();

        for (idx, rm) in raw_msgs.iter().enumerate() {
            let Some(mobj) = rm.as_object() else {
                report.push_warning("skipped malformed message in Claude conversation");
                continue;
            };
            let role_raw = mobj
                .get("sender")
                .or_else(|| mobj.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(role) = parse_role(role_raw) else {
                report.push_warning(format!(
                    "skipped Claude message with unknown sender {role_raw:?}"
                ));
                continue;
            };

            let (content_from_blocks, reasoning) =
                extract_content_and_reasoning(mobj.get("content"));
            let fallback_text = mobj
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let content = if !content_from_blocks.trim().is_empty() {
                content_from_blocks
            } else {
                fallback_text
            };

            let msg_source_id = extract_str(mobj, &["uuid", "id"]);
            let model_id = if role == Role::Assistant {
                extract_model_name(mobj.get("model")).or_else(|| conv_model.clone())
            } else {
                None
            };
            let provider_id =
                infer_provider(role, model_id.as_deref(), Some(ProviderKind::Anthropic));
            let msg_time =
                parse_timestamp(mobj.get("created_at").or_else(|| mobj.get("updated_at")));
            let attachments = parse_claude_attachments(mobj, msg_source_id.as_deref(), idx);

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
                let parent_id = extract_str(mobj, &["parent_message_uuid", "parent_id"])
                    .filter(|p| msg_ids.contains(p));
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

        if has_tree_links {
            for node in &mut parsed_nodes {
                if let Some(kids) = children_map.remove(&node.source_id) {
                    node.children_order = kids;
                }
            }
            let active_leaf = extract_str(obj, &["current_leaf_message_uuid"]);
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Graph {
                    nodes: parsed_nodes,
                    active_leaf_source_id: active_leaf,
                },
            });
        } else {
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Linear(parsed_linear),
            });
        }
    }

    Ok(out)
}

fn parse_claude_attachments(
    mobj: &serde_json::Map<String, Value>,
    msg_id: Option<&str>,
    msg_idx: usize,
) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    let salt = msg_id.unwrap_or("msg");

    if let Some(arr) = mobj.get("attachments").and_then(Value::as_array) {
        for (i, a) in arr.iter().enumerate() {
            if let Some(ao) = a.as_object() {
                let name = extract_str(ao, &["file_name", "name"])
                    .unwrap_or_else(|| "attachment".to_owned());
                let mime_type = extract_str(ao, &["file_type", "mime_type"])
                    .unwrap_or_else(|| "application/octet-stream".to_owned());
                let size_bytes = ao
                    .get("file_size")
                    .or_else(|| ao.get("size"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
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

    if let Some(files) = mobj.get("files").and_then(Value::as_array) {
        for (i, f) in files.iter().enumerate() {
            if let Some(fo) = f.as_object()
                && let Some(name) = extract_str(fo, &["file_name", "name"])
            {
                let mime_type = extract_str(fo, &["file_type", "mime_type"])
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
                    size_bytes: fo.get("file_size").and_then(Value::as_u64).unwrap_or(0),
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

fn parse_cherry_studio(
    text: &str,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Cherry Studio export JSON: {e}")))?;
    let Some(root_obj) = root.as_object() else {
        return Err(StoreError::Import(
            "Cherry Studio export must be a JSON object".to_owned(),
        ));
    };

    // Optional topic titles recovered from localStorage redux snapshot (best-effort).
    let ls_topic_names = extract_cherry_localstorage_topic_names(root_obj);

    if let Some(idb) = root_obj
        .get("indexedDB")
        .or_else(|| root_obj.get("indexeddb"))
        .and_then(Value::as_object)
    {
        return parse_cherry_indexeddb(idb, &ls_topic_names, report);
    }

    let list = root_obj
        .get("topics")
        .or_else(|| root_obj.get("conversations"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            StoreError::Import(
                "Cherry Studio export missing `indexedDB`, `topics`, or `conversations`".to_owned(),
            )
        })?;

    let empty_blocks: HashMap<String, &Value> = HashMap::new();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        if let Some(conv) =
            parse_cherry_topic_entry(item, None, &empty_blocks, &ls_topic_names, report)
        {
            out.push(conv);
        } else {
            report.skipped += 1;
        }
    }
    Ok(out)
}

fn parse_cherry_indexeddb(
    idb: &serde_json::Map<String, Value>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    // Index optional message_blocks by block id and by messageId.
    let mut blocks_by_id: HashMap<String, &Value> = HashMap::new();
    let mut blocks_by_msg: HashMap<String, Vec<&Value>> = HashMap::new();
    if let Some(raw_blocks) = idb.get("message_blocks") {
        match raw_blocks {
            Value::Array(arr) => {
                for b in arr {
                    if let Some(bo) = b.as_object() {
                        if let Some(id) = extract_str(bo, &["id"]) {
                            blocks_by_id.insert(id, b);
                        }
                        if let Some(mid) = extract_str(bo, &["messageId", "message_id"]) {
                            blocks_by_msg.entry(mid).or_default().push(b);
                        }
                    }
                }
            }
            Value::Object(map) => {
                for (k, b) in map {
                    blocks_by_id.insert(k.clone(), b);
                    if let Some(mid) = b
                        .as_object()
                        .and_then(|bo| extract_str(bo, &["messageId", "message_id"]))
                    {
                        blocks_by_msg.entry(mid).or_default().push(b);
                    }
                }
            }
            _ => {}
        }
    }

    // Group separate `indexedDB.messages` records by topicId if present.
    let mut messages_by_topic: HashMap<String, Vec<&Value>> = HashMap::new();
    let mut topic_order_from_messages: Vec<String> = Vec::new();
    if let Some(raw_msgs) = idb.get("messages") {
        match raw_msgs {
            Value::Array(arr) => {
                for m in arr {
                    if let Some(mo) = m.as_object() {
                        let tid = extract_str(mo, &["topicId", "topic_id", "conversationId"])
                            .unwrap_or_else(|| "default-topic".to_owned());
                        if !messages_by_topic.contains_key(&tid) {
                            topic_order_from_messages.push(tid.clone());
                        }
                        messages_by_topic.entry(tid).or_default().push(m);
                    }
                }
            }
            Value::Object(map) => {
                for (tid, val) in map {
                    if let Some(arr) = val.as_array() {
                        if !messages_by_topic.contains_key(tid) {
                            topic_order_from_messages.push(tid.clone());
                        }
                        let entry = messages_by_topic.entry(tid.clone()).or_default();
                        for m in arr {
                            entry.push(m);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut handled_topics: HashSet<String> = HashSet::new();

    if let Some(raw_topics) = idb.get("topics") {
        let topic_items: Vec<&Value> = match raw_topics {
            Value::Array(arr) => arr.iter().collect(),
            Value::Object(map) => map.values().collect(),
            _ => Vec::new(),
        };
        for item in topic_items {
            let tid = item
                .as_object()
                .and_then(|o| extract_str(o, &["id", "topicId"]));
            let extra_msgs = tid
                .as_deref()
                .and_then(|id| messages_by_topic.get(id))
                .map(Vec::as_slice);
            if let Some(ref id) = tid {
                handled_topics.insert(id.clone());
            }
            if let Some(conv) = parse_cherry_topic_entry_with_block_index(
                item,
                extra_msgs,
                &blocks_by_id,
                &blocks_by_msg,
                ls_topic_names,
                report,
            ) {
                out.push(conv);
            } else {
                report.skipped += 1;
            }
        }
    }

    // Any topics present only in `indexedDB.messages` (without a `topics` row).
    for tid in topic_order_from_messages {
        if handled_topics.contains(&tid) {
            continue;
        }
        if let Some(msgs) = messages_by_topic.get(&tid) {
            let parsed_msgs = parse_cherry_messages(msgs, &blocks_by_id, &blocks_by_msg, report);
            let title = ls_topic_names.get(&tid).cloned();
            out.push(ParsedConversation {
                source_id: Some(tid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(parsed_msgs),
            });
        }
    }

    Ok(out)
}

fn parse_cherry_topic_entry(
    item: &Value,
    extra_msgs: Option<&[&Value]>,
    blocks_by_id: &HashMap<String, &Value>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let empty_msg_blocks: HashMap<String, Vec<&Value>> = HashMap::new();
    parse_cherry_topic_entry_with_block_index(
        item,
        extra_msgs,
        blocks_by_id,
        &empty_msg_blocks,
        ls_topic_names,
        report,
    )
}

fn parse_cherry_topic_entry_with_block_index(
    item: &Value,
    extra_msgs: Option<&[&Value]>,
    blocks_by_id: &HashMap<String, &Value>,
    blocks_by_msg: &HashMap<String, Vec<&Value>>,
    ls_topic_names: &HashMap<String, String>,
    report: &mut ImportReport,
) -> Option<ParsedConversation> {
    let Some(obj) = item.as_object() else {
        report.push_warning("skipped malformed Cherry Studio topic entry");
        return None;
    };
    let source_id = extract_str(obj, &["id", "topicId", "uuid"]);
    let title = extract_str(obj, &["name", "title"]).or_else(|| {
        source_id
            .as_deref()
            .and_then(|id| ls_topic_names.get(id).cloned())
    });
    let created_at = parse_timestamp(obj.get("createdAt").or_else(|| obj.get("created_at")));
    let updated_at = parse_timestamp(obj.get("updatedAt").or_else(|| obj.get("updated_at")));

    let embedded: Vec<&Value> = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.iter().collect())
        .unwrap_or_default();

    let combined: Vec<&Value> = if !embedded.is_empty() {
        embedded
    } else if let Some(ext) = extra_msgs {
        ext.to_vec()
    } else {
        Vec::new()
    };

    let parsed_msgs = parse_cherry_messages(&combined, blocks_by_id, blocks_by_msg, report);
    Some(ParsedConversation {
        source_id,
        title,
        created_at,
        updated_at,
        body: ParsedBody::Linear(parsed_msgs),
    })
}

fn parse_cherry_messages(
    raw_msgs: &[&Value],
    blocks_by_id: &HashMap<String, &Value>,
    blocks_by_msg: &HashMap<String, Vec<&Value>>,
    report: &mut ImportReport,
) -> Vec<ParsedMessage> {
    let mut out = Vec::with_capacity(raw_msgs.len());
    for rm in raw_msgs {
        let Some(mobj) = rm.as_object() else {
            report.push_warning("skipped malformed Cherry Studio message");
            continue;
        };
        let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        let Some(role) = parse_role(role_raw) else {
            report.push_warning(format!(
                "skipped Cherry Studio message with unknown role {role_raw:?}"
            ));
            continue;
        };

        let msg_id = extract_str(mobj, &["id", "uuid"]);
        let (mut content, mut reasoning) = extract_content_and_reasoning(mobj.get("content"));

        if let Some(explicit_reasoning) = extract_str(
            mobj,
            &["reasoning_content", "reasoningContent", "reasoning"],
        ) && reasoning.is_none()
        {
            reasoning = Some(explicit_reasoning);
        }

        // Resolve Cherry Studio v1.2+ message blocks if content is empty or blocks are linked.
        if content.trim().is_empty() {
            let mut block_values: Vec<&Value> = Vec::new();
            if let Some(block_refs) = mobj.get("blocks").and_then(Value::as_array) {
                for br in block_refs {
                    match br {
                        Value::String(bid) => {
                            if let Some(&bv) = blocks_by_id.get(bid) {
                                block_values.push(bv);
                            }
                        }
                        Value::Object(_) => block_values.push(br),
                        _ => {}
                    }
                }
            }
            if block_values.is_empty()
                && let Some(mid) = msg_id.as_deref()
                && let Some(bvs) = blocks_by_msg.get(mid)
            {
                block_values.extend(bvs.iter().copied());
            }
            if !block_values.is_empty() {
                let arr = Value::Array(block_values.into_iter().cloned().collect());
                let (b_text, b_reasoning) = extract_content_and_reasoning(Some(&arr));
                if !b_text.trim().is_empty() {
                    content = b_text;
                }
                if reasoning.is_none() {
                    reasoning = b_reasoning;
                }
            }
        }

        let model_id = if role == Role::Assistant {
            extract_model_name(mobj.get("model"))
                .or_else(|| extract_str(mobj, &["modelId", "model_id"]))
        } else {
            None
        };
        let provider_id = infer_provider(role, model_id.as_deref(), None);
        let created_at = parse_timestamp(
            mobj.get("createdAt")
                .or_else(|| mobj.get("created_at"))
                .or_else(|| mobj.get("timestamp")),
        );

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

fn extract_cherry_localstorage_topic_names(
    root: &serde_json::Map<String, Value>,
) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(ls) = root.get("localStorage").and_then(Value::as_object) else {
        return names;
    };
    let Some(persist_raw) = ls.get("persist:cherry-studio").and_then(Value::as_str) else {
        return names;
    };
    let Ok(Value::Object(persist)) = serde_json::from_str::<Value>(persist_raw) else {
        return names;
    };
    let Some(assistants_raw) = persist.get("assistants").and_then(Value::as_str) else {
        return names;
    };
    let Ok(Value::Object(assistants_obj)) = serde_json::from_str::<Value>(assistants_raw) else {
        return names;
    };
    if let Some(assistants) = assistants_obj.get("assistants").and_then(Value::as_array) {
        for assistant in assistants {
            if let Some(topics) = assistant.get("topics").and_then(Value::as_array) {
                for topic in topics {
                    if let Some(to) = topic.as_object()
                        && let (Some(id), Some(name)) = (
                            extract_str(to, &["id"]),
                            extract_str(to, &["name", "title"]),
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

// ---------------------------------------------------------------------------
// Parser 3: Chatbox (`chat-sessions`)
// ---------------------------------------------------------------------------

fn parse_chatbox(text: &str, report: &mut ImportReport) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Chatbox export JSON: {e}")))?;

    // Note: Intentionally ignore any `settings` section so API keys are never touched.
    let sessions: &[Value] = match &root {
        Value::Object(obj) => obj
            .get("chat-sessions")
            .or_else(|| obj.get("chatSessions"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                StoreError::Import("Chatbox export missing `chat-sessions` array".to_owned())
            })?,
        Value::Array(arr) => arr.as_slice(),
        _ => {
            return Err(StoreError::Import(
                "Chatbox export must be a JSON object or array".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(sessions.len());
    for session in sessions {
        let Some(sobj) = session.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped malformed Chatbox session entry");
            continue;
        };

        let source_id = extract_str(sobj, &["id", "uuid"]);
        let title = extract_str(sobj, &["name", "title"]);
        let created_at = parse_timestamp(sobj.get("createdAt").or_else(|| sobj.get("created_at")));
        let updated_at = parse_timestamp(sobj.get("updatedAt").or_else(|| sobj.get("updated_at")));

        let Some(raw_msgs) = sobj.get("messages").and_then(Value::as_array) else {
            report.skipped += 1;
            report.push_warning("skipped Chatbox session missing messages array");
            continue;
        };

        let mut parsed_msgs = Vec::with_capacity(raw_msgs.len());
        for rm in raw_msgs {
            let Some(mobj) = rm.as_object() else {
                report.push_warning("skipped malformed message in Chatbox session");
                continue;
            };
            let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
            let Some(role) = parse_role(role_raw) else {
                report.push_warning(format!(
                    "skipped Chatbox message with unknown role {role_raw:?}"
                ));
                continue;
            };

            let (mut content, mut reasoning) = extract_content_and_reasoning(
                mobj.get("contentParts").or_else(|| mobj.get("content")),
            );
            if content.trim().is_empty()
                && let Some(c) = mobj.get("content").and_then(Value::as_str)
            {
                content = c.to_owned();
            }
            if reasoning.is_none() {
                reasoning = extract_str(
                    mobj,
                    &["reasoningContent", "reasoning_content", "reasoning"],
                );
            }

            let model_id = if role == Role::Assistant {
                extract_model_name(mobj.get("model"))
            } else {
                None
            };
            let provider_id = infer_provider(role, model_id.as_deref(), None);
            let msg_time = parse_timestamp(
                mobj.get("timestamp")
                    .or_else(|| mobj.get("createdAt"))
                    .or_else(|| mobj.get("created_at")),
            );

            parsed_msgs.push(ParsedMessage {
                source_id: extract_str(mobj, &["id", "uuid"]),
                role,
                content,
                reasoning,
                model_id,
                provider_id,
                created_at: msg_time,
                attachments: Vec::new(),
            });
        }

        out.push(ParsedConversation {
            source_id,
            title,
            created_at,
            updated_at,
            body: ParsedBody::Linear(parsed_msgs),
        });
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Parser 4: Open WebUI (with full branch tree preservation)
// ---------------------------------------------------------------------------

fn parse_open_webui(text: &str, report: &mut ImportReport) -> StoreResult<Vec<ParsedConversation>> {
    let root: Value = serde_json::from_str(text)
        .map_err(|e| StoreError::Import(format!("invalid Open WebUI export JSON: {e}")))?;

    let entries: Vec<&Value> = match &root {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![&root],
        _ => {
            return Err(StoreError::Import(
                "Open WebUI export must be a JSON array or object".to_owned(),
            ));
        }
    };

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(eobj) = entry.as_object() else {
            report.skipped += 1;
            report.push_warning("skipped non-object entry in Open WebUI export");
            continue;
        };

        let chat_obj = eobj.get("chat").and_then(Value::as_object).unwrap_or(eobj);

        let source_id = extract_str(eobj, &["id"]).or_else(|| extract_str(chat_obj, &["id"]));
        let title = extract_str(eobj, &["title"]).or_else(|| extract_str(chat_obj, &["title"]));
        let created_at = parse_timestamp(
            eobj.get("created_at")
                .or_else(|| chat_obj.get("timestamp"))
                .or_else(|| chat_obj.get("created_at")),
        );
        let updated_at = parse_timestamp(
            eobj.get("updated_at")
                .or_else(|| chat_obj.get("updated_at")),
        );
        let default_model = chat_obj
            .get("models")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|v| extract_model_name(Some(v)));

        // Prefer `chat.history.messages` map so branching trees are preserved.
        if let Some(history) = chat_obj.get("history").and_then(Value::as_object)
            && let Some(msg_map) = history.get("messages").and_then(Value::as_object)
            && !msg_map.is_empty()
        {
            let active_leaf = extract_str(history, &["currentId", "current_id"]);
            let mut nodes = Vec::with_capacity(msg_map.len());
            for (map_key, mval) in msg_map {
                let Some(mobj) = mval.as_object() else {
                    report.push_warning("skipped malformed Open WebUI history node");
                    continue;
                };
                let node_id = extract_str(mobj, &["id"]).unwrap_or_else(|| map_key.clone());
                let parent_id = extract_str(mobj, &["parentId", "parent_id"]);
                let children_order: Vec<String> = mobj
                    .get("childrenIds")
                    .or_else(|| mobj.get("children_ids"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                let parsed_msg = parse_open_webui_message(mobj, default_model.as_deref(), report);
                nodes.push(ParsedGraphNode {
                    source_id: node_id,
                    parent_source_id: parent_id,
                    children_order,
                    message: parsed_msg,
                });
            }

            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Graph {
                    nodes,
                    active_leaf_source_id: active_leaf,
                },
            });
            continue;
        }

        // Fall back to flat `chat.messages` array.
        if let Some(raw_msgs) = chat_obj.get("messages").and_then(Value::as_array) {
            let mut linear = Vec::with_capacity(raw_msgs.len());
            for rm in raw_msgs {
                let Some(mobj) = rm.as_object() else {
                    report.push_warning("skipped malformed Open WebUI message");
                    continue;
                };
                if let Some(pm) = parse_open_webui_message(mobj, default_model.as_deref(), report) {
                    linear.push(pm);
                }
            }
            out.push(ParsedConversation {
                source_id,
                title,
                created_at,
                updated_at,
                body: ParsedBody::Linear(linear),
            });
        } else {
            report.skipped += 1;
            report.push_warning("skipped Open WebUI entry with neither history nor messages");
        }
    }

    Ok(out)
}

fn parse_open_webui_message(
    mobj: &serde_json::Map<String, Value>,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = mobj.get("role").and_then(Value::as_str).unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped Open WebUI message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) = extract_content_and_reasoning(mobj.get("content"));
    if reasoning.is_none() {
        reasoning = extract_str(mobj, &["reasoning", "reasoning_content", "thinking"]);
    }

    let model_id = if role == Role::Assistant {
        extract_model_name(mobj.get("model"))
            .or_else(|| extract_str(mobj, &["modelName", "model_name"]))
            .or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        mobj.get("timestamp")
            .or_else(|| mobj.get("created_at"))
            .or_else(|| mobj.get("createdAt")),
    );

    Some(ParsedMessage {
        source_id: extract_str(mobj, &["id"]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// Parser 5: Shale Native JSON (`export_conversation_json` round-trip)
// ---------------------------------------------------------------------------

fn parse_shale_json(text: &str, report: &mut ImportReport) -> StoreResult<Vec<ParsedConversation>> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        let arr: Vec<Value> = serde_json::from_str(trimmed)
            .map_err(|e| StoreError::Import(format!("invalid Shale JSON array: {e}")))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let item_str = serde_json::to_string(&item)?;
            match parse_conversation_json(&item_str) {
                Ok(tree) => out.push(ParsedConversation {
                    source_id: Some(tree.conversation().id.to_string()),
                    title: Some(tree.conversation().title.clone()),
                    created_at: Some(tree.conversation().created_at),
                    updated_at: Some(tree.conversation().updated_at),
                    body: ParsedBody::NativeTree(tree),
                }),
                Err(err) => {
                    report.skipped += 1;
                    report.push_warning(format!("skipped invalid Shale JSON entry: {err}"));
                }
            }
        }
        Ok(out)
    } else {
        let tree = parse_conversation_json(trimmed).map_err(|e| match e {
            StoreError::Json(je) => StoreError::Import(format!("invalid Shale JSON export: {je}")),
            other => other,
        })?;
        Ok(vec![ParsedConversation {
            source_id: Some(tree.conversation().id.to_string()),
            title: Some(tree.conversation().title.clone()),
            created_at: Some(tree.conversation().created_at),
            updated_at: Some(tree.conversation().updated_at),
            body: ParsedBody::NativeTree(tree),
        }])
    }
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

fn parse_jsonl(
    text: &str,
    default_title: Option<&str>,
    report: &mut ImportReport,
) -> StoreResult<Vec<ParsedConversation>> {
    let mut conversations: Vec<ParsedConversation> = Vec::new();
    let mut grouped_order: Vec<String> = Vec::new();
    let mut grouped_msgs: HashMap<String, (Option<String>, Vec<ParsedMessage>)> = HashMap::new();
    let mut ungrouped_msgs: Vec<ParsedMessage> = Vec::new();
    let mut valid_lines: usize = 0;
    let mut parse_errors: usize = 0;

    for (line_idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let val: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                parse_errors += 1;
                report.skipped += 1;
                report.push_warning(format!(
                    "skipped malformed JSONL line {}: {err}",
                    line_idx + 1
                ));
                continue;
            }
        };
        let Some(obj) = val.as_object() else {
            parse_errors += 1;
            report.skipped += 1;
            report.push_warning(format!("skipped non-object JSONL line {}", line_idx + 1));
            continue;
        };

        // Shape A: OpenAI fine-tuning record `{ "messages": [ { "role": ..., "content": ... } ] }`
        if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
            let record_model = extract_model_name(obj.get("model"));
            let record_time = parse_timestamp(
                obj.get("created_at")
                    .or_else(|| obj.get("createdAt"))
                    .or_else(|| obj.get("timestamp")),
            );
            let mut msgs = Vec::with_capacity(arr.len());
            for item in arr {
                if let Some(mo) = item.as_object()
                    && let Some(pm) = parse_jsonl_message(mo, record_model.as_deref(), report)
                {
                    msgs.push(pm);
                }
            }
            valid_lines += 1;
            let source_id = extract_str(obj, &["id", "conversation_id", "uuid"])
                .or_else(|| Some(format!("jsonl-line-{}", line_idx + 1)));
            let title = extract_str(obj, &["title", "name"]);
            conversations.push(ParsedConversation {
                source_id,
                title,
                created_at: record_time,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            });
            continue;
        }

        // Shape B: Per-line message `{ "role": ..., "content": ..., "model"?, "created_at"? }`
        if let Some(pm) = parse_jsonl_message(obj, None, report) {
            valid_lines += 1;
            if let Some(cid) = extract_str(obj, &["conversation_id", "session_id", "chat_id"]) {
                let title = extract_str(obj, &["title", "conversation_title"]);
                if !grouped_msgs.contains_key(&cid) {
                    grouped_order.push(cid.clone());
                }
                let entry = grouped_msgs
                    .entry(cid)
                    .or_insert_with(|| (None, Vec::new()));
                if entry.0.is_none() && title.is_some() {
                    entry.0 = title;
                }
                entry.1.push(pm);
            } else {
                ungrouped_msgs.push(pm);
            }
        } else {
            report.skipped += 1;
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
            conversations.push(ParsedConversation {
                source_id: Some(cid),
                title,
                created_at: None,
                updated_at: None,
                body: ParsedBody::Linear(msgs),
            });
        }
    }

    if !ungrouped_msgs.is_empty() {
        conversations.push(ParsedConversation {
            source_id: None,
            title: default_title
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            created_at: None,
            updated_at: None,
            body: ParsedBody::Linear(ungrouped_msgs),
        });
    }

    Ok(conversations)
}

fn parse_jsonl_message(
    obj: &serde_json::Map<String, Value>,
    default_model: Option<&str>,
    report: &mut ImportReport,
) -> Option<ParsedMessage> {
    let role_raw = obj
        .get("role")
        .or_else(|| obj.get("sender"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(role) = parse_role(role_raw) else {
        report.push_warning(format!(
            "skipped JSONL message with unknown role {role_raw:?}"
        ));
        return None;
    };

    let (content, mut reasoning) =
        extract_content_and_reasoning(obj.get("content").or_else(|| obj.get("text")));
    if reasoning.is_none() {
        reasoning = extract_str(obj, &["reasoning", "reasoning_content", "thinking"]);
    }
    if content.trim().is_empty() {
        report.push_warning("skipped JSONL message with empty content");
        return None;
    }

    let model_id = if role == Role::Assistant {
        extract_model_name(obj.get("model")).or_else(|| default_model.map(str::to_owned))
    } else {
        None
    };
    let provider_id = infer_provider(role, model_id.as_deref(), None);
    let created_at = parse_timestamp(
        obj.get("created_at")
            .or_else(|| obj.get("createdAt"))
            .or_else(|| obj.get("timestamp")),
    );

    Some(ParsedMessage {
        source_id: extract_str(obj, &["id", "uuid"]),
        role,
        content,
        reasoning,
        model_id,
        provider_id,
        created_at,
        attachments: Vec::new(),
    })
}
