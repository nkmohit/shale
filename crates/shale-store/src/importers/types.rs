//! Public configuration, input, format, and report types for universal chat imports.

use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Hard upper bound on total input bytes buffered during a single import (128 MiB).
///
/// ChatGPT files and directories are streamed one conversation at a time, so by
/// default this bound does not apply to them (see [`ImportOptions::max_bytes`]).
pub const MAX_IMPORT_BYTES: usize = 128 * 1024 * 1024;

/// Hard upper bound on total messages imported in a single import run (200,000).
///
/// Like [`MAX_IMPORT_BYTES`], this does not apply to streamed ChatGPT paths.
pub const MAX_IMPORT_MESSAGES: usize = 200_000;

/// Hard upper bound on JSON nesting depth checked before deserialization.
pub const MAX_IMPORT_JSON_DEPTH: usize = 128;

/// Maximum prefix size inspected by [`super::detect_import_format`] (256 KiB).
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

/// Configuration options for [`crate::Store::import_auto`] and [`super::import_auto`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOptions {
    /// Explicit format override; when `None`, [`super::detect_import_format`] is used.
    pub format_override: Option<ImportSourceFormat>,
    /// When `true` (default), conversations whose deterministic ID already exists
    /// in the store are skipped rather than duplicated.
    pub skip_existing: bool,
    /// Optional fallback title for single-conversation formats (Markdown, raw JSONL)
    /// when the content itself carries no title.
    pub default_title: Option<String>,
    /// Maximum input bytes accepted; always clamped to [`MAX_IMPORT_BYTES`].
    ///
    /// ChatGPT files and directories are exempt while `skip_existing` is set and
    /// `max_bytes`, `max_json_depth`, and `max_messages` keep their defaults:
    /// they are streamed with per-conversation bounds and commits. Tightening any
    /// of them selects the bounded, all-or-nothing import instead.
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
    /// Whether a ChatGPT path may use the streaming importer, which enforces
    /// per-conversation limits only and always skips existing conversations.
    pub(super) fn allows_chatgpt_streaming(&self) -> bool {
        self.skip_existing
            && self.max_bytes >= MAX_IMPORT_BYTES
            && self.max_json_depth >= MAX_IMPORT_JSON_DEPTH
            && self.max_messages >= MAX_IMPORT_MESSAGES
    }

    pub(super) fn effective_max_bytes(&self) -> usize {
        self.max_bytes.min(MAX_IMPORT_BYTES)
    }

    pub(super) fn effective_max_depth(&self) -> usize {
        self.max_json_depth.min(MAX_IMPORT_JSON_DEPTH)
    }

    pub(super) fn effective_max_messages(&self) -> usize {
        self.max_messages.min(MAX_IMPORT_MESSAGES)
    }
}

/// Rich outcome summary returned by [`crate::Store::import_auto`] and [`super::import_auto`].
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
    /// Whether the import stopped early due to a cancellation request. The counts
    /// then describe the conversations that were already committed.
    #[serde(default)]
    pub cancelled: bool,
}

impl ImportReport {
    pub(super) fn new(format: ImportSourceFormat) -> Self {
        Self {
            format,
            conversations_imported: 0,
            messages_imported: 0,
            skipped: 0,
            warnings: Vec::new(),
            cancelled: false,
        }
    }

    /// Copies the running totals of the streaming ChatGPT importer.
    pub(super) fn set_chatgpt_totals(&mut self, totals: &crate::import_chatgpt::ImportReport) {
        self.conversations_imported = totals.imported_conversations;
        self.messages_imported = totals.imported_messages;
        self.skipped = totals.skipped_existing + totals.skipped_invalid;
        self.cancelled = totals.cancelled;
    }

    pub(super) fn push_warning(&mut self, msg: impl Into<String>) {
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

/// Flexible input source accepted by [`crate::Store::import_auto`] and [`super::import_auto`].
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
