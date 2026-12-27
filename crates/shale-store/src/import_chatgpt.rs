//! Streaming importer for ChatGPT data exports (`conversations.json`).
//!
//! # Input
//! * a single `conversations.json`,
//! * sharded `conversations-000.json`, `conversations-001.json`, … files, or
//! * a directory containing either layout.
//!
//! Each file is a top-level JSON array that can reach hundreds of megabytes, so
//! it is never loaded whole: [`ConversationReader`] copies one conversation at a
//! time out of the array, and the converter commits it in its own SQLite
//! transaction before the next one is read. A conversation above the size limits
//! is read past without being kept in memory, and counted as skipped.
//!
//! # Conversion
//! ChatGPT stores each conversation as a `mapping` graph of nodes, many of which
//! are not user-visible (hidden system prompts, tool invocations, tool output,
//! reasoning summaries). Those nodes are dropped, except that Canvas documents
//! are kept as titled code blocks and generated images as placeholders, both on
//! the assistant side. Every surviving node is
//! re-parented onto its nearest surviving ancestor so that **every branch point
//! (edited prompts, regenerated answers) is preserved**. Sibling timestamps are
//! forced strictly increasing in the original `children` order so the branch
//! selector (`< 2/3 >`) matches ChatGPT.
//!
//! Identifiers are deterministic: UUID node ids are kept as-is and any other id
//! is hashed into a UUID, so re-importing the same export is idempotent.
//! Conversations that already exist locally are skipped, never overwritten.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use serde::de::{self, DeserializeOwned, DeserializeSeed, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use shale_core::{
    Attachment, AttachmentId, AttachmentKind, Conversation, ConversationId, ConversationTree,
    CoreResult, Message, MessageId, MessageStatus, ProviderKind, Role,
};
use uuid::Uuid;

use crate::db::Store;
use crate::embedded_document::{
    EditNumbers, clean_document_name, conversation_warning, fenced, language_for_document_type,
    render_document, render_partial_edit,
};
use crate::error::{StoreError, StoreResult};
use crate::importers::common::{MAX_MODEL_NAME_BYTES, is_raw_value_key, truncate_title};
use crate::importers::quoted_title;
use crate::repo::{
    imported_conversation_exists_tx, imported_message_exists_tx, insert_branch_choices_tx,
    insert_conversation_tx, insert_message_tx,
};

/// Outcome counters for an import run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Conversations newly written to the database.
    pub imported_conversations: u64,
    /// Messages newly written to the database.
    pub imported_messages: u64,
    /// Conversations skipped because they already exist locally.
    pub skipped_existing: u64,
    /// Conversations skipped because they were malformed or had no visible messages.
    pub skipped_invalid: u64,
    /// Whether the import stopped early due to a cancellation request.
    pub cancelled: bool,
}

impl ImportReport {
    fn processed(&self) -> u64 {
        self.imported_conversations + self.skipped_existing + self.skipped_invalid
    }

    /// Human-readable one-line summary.
    #[must_use]
    pub fn summary(&self) -> String {
        let skipped = self.skipped_existing + self.skipped_invalid;
        format!(
            "Imported {} conversations ({} messages), skipped {skipped}",
            self.imported_conversations, self.imported_messages
        )
    }
}

/// Notifications delivered while a streaming import runs.
pub(crate) enum StreamEvent<'a> {
    /// Running totals of everything committed or skipped so far.
    Progress(&'a ImportReport),
    /// One conversation was skipped as invalid, with a human-readable reason.
    SkippedInvalid(String),
    /// One conversation was imported without some of its content. Names the chat.
    Warning(String),
}

/// How often (in processed conversations) the progress callback fires.
const PROGRESS_INTERVAL: u64 = 25;

/// Hard nesting depth limit enforced during ChatGPT JSON deserialization and
/// iterative marker stripping.
pub const MAX_JSON_NESTING_DEPTH: usize = 64;

/// Maximum number of `mapping` nodes accepted for a single imported conversation.
pub const MAX_CONVERSATION_NODES: usize = 10_000;

/// Maximum number of JSON values buffered while decoding one conversation.
pub const MAX_CONVERSATION_JSON_VALUES: usize = 500_000;

/// Maximum number of JSON values buffered while decoding one Canvas tool call,
/// which holds a handful of fields or a list of edits.
const MAX_CANVAS_JSON_VALUES: usize = 20_000;

/// Maximum total UTF-8 string bytes buffered while decoding one conversation.
pub const MAX_CONVERSATION_TEXT_BYTES: usize = 32 * 1024 * 1024;

/// Maximum bytes of one conversation as written in the file. Escapes such as `\u4e2d`
/// make the file larger than the text, so this is above [`MAX_CONVERSATION_TEXT_BYTES`].
const MAX_CONVERSATION_JSON_BYTES: usize = 4 * MAX_CONVERSATION_TEXT_BYTES;

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Imports a ChatGPT export from a file or a directory of shards.
pub fn import_chatgpt_export(store: &Store, path: &Path) -> StoreResult<ImportReport> {
    import_chatgpt_export_with_progress(store, path, |_| {})
}

/// Like [`import_chatgpt_export`], invoking `progress` every few conversations
/// with the running totals.
pub fn import_chatgpt_export_with_progress(
    store: &Store,
    path: &Path,
    progress: impl FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    let cancel = AtomicBool::new(false);
    import_chatgpt_export_with_progress_cancellable(store, path, &cancel, progress)
}

/// Like [`import_chatgpt_export_with_progress`], checking `cancel` between files
/// and conversations so long imports can stop cleanly on shutdown.
///
/// When cancelled, returns `Ok(report)` with `report.cancelled == true` and the
/// running totals of already-committed conversations.
pub fn import_chatgpt_export_with_progress_cancellable(
    store: &Store,
    path: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&ImportReport),
) -> StoreResult<ImportReport> {
    if cancel.load(Ordering::Acquire) {
        let report = ImportReport {
            cancelled: true,
            ..Default::default()
        };
        progress(&report);
        return Ok(report);
    }

    let files = collect_input_files(path)?;
    let mut incomplete_content_warnings = 0u64;
    let result = stream_export_files(store, &files, cancel, true, &mut |event| match event {
        StreamEvent::Progress(report) => progress(report),
        StreamEvent::SkippedInvalid(_) => {}
        StreamEvent::Warning(_) => incomplete_content_warnings += 1,
    });
    // This entry point's report has no warning list. The warnings name the chat, so
    // only their number may go to the log.
    if incomplete_content_warnings > 0 {
        tracing::info!(
            warnings = incomplete_content_warnings,
            "ChatGPT conversations imported without some of their content"
        );
    }
    let total = result.map_err(|interrupted| interrupted.source)?;
    progress(&total);
    Ok(total)
}

/// An error that ended a streaming import, with what was done before it.
pub(crate) struct InterruptedImport {
    pub(crate) source: StoreError,
    pub(crate) totals: ImportReport,
}

/// Remark for the report about chats that an earlier import already stored.
pub(crate) fn already_stored_warning(count: u64) -> String {
    let chats = if count == 1 { "chat" } else { "chats" };
    format!("skipped {count} {chats} already in Shale")
}

/// Streams already-resolved export `files` in order, one SQLite transaction per
/// conversation.
///
/// Conversations committed before an error stay in the database, so when anything
/// was processed the totals are delivered as a last [`StreamEvent::Progress`]
/// before the error is returned.
pub(crate) fn stream_export_files(
    store: &Store,
    files: &[PathBuf],
    cancel: &AtomicBool,
    optimize_fts: bool,
    on_event: &mut dyn FnMut(StreamEvent<'_>),
) -> Result<ImportReport, InterruptedImport> {
    let mut totals = ImportReport::default();
    let mut result = Ok(());
    for file in files {
        if cancel.load(Ordering::Acquire) {
            totals.cancelled = true;
            break;
        }
        // A blank shard next to real ones is harmless; a blank lone file is not
        // an export and must fail to parse.
        let allow_blank = files.len() > 1;
        result = stream_export_file(store, file, allow_blank, cancel, &mut totals, on_event);
        if result.is_err() || totals.cancelled {
            break;
        }
    }
    if result.is_ok() && optimize_fts && !totals.cancelled && totals.imported_messages > 0 {
        result = store.optimize_fts();
    }
    match result {
        Ok(()) => Ok(totals),
        Err(source) => {
            if totals.processed() > 0 {
                on_event(StreamEvent::Progress(&totals));
            }
            Err(InterruptedImport { source, totals })
        }
    }
}

/// Streams a single already-opened verified export `file`, one SQLite transaction per
/// conversation, without reopening the path.
pub(crate) fn stream_export_open_file(
    store: &Store,
    file: File,
    cancel: &AtomicBool,
    optimize_fts: bool,
    on_event: &mut dyn FnMut(StreamEvent<'_>),
) -> Result<ImportReport, InterruptedImport> {
    let mut totals = ImportReport::default();
    let mut result = if cancel.load(Ordering::Acquire) {
        totals.cancelled = true;
        Ok(())
    } else {
        let reader = BufReader::with_capacity(256 * 1024, file);
        run_import(store, reader, Some(cancel), &mut totals, on_event)
    };
    if result.is_ok() && optimize_fts && !totals.cancelled && totals.imported_messages > 0 {
        result = store.optimize_fts();
    }
    match result {
        Ok(()) => Ok(totals),
        Err(source) => {
            if totals.processed() > 0 {
                on_event(StreamEvent::Progress(&totals));
            }
            Err(InterruptedImport { source, totals })
        }
    }
}

fn stream_export_file(
    store: &Store,
    file: &Path,
    allow_blank: bool,
    cancel: &AtomicBool,
    total: &mut ImportReport,
    on_event: &mut dyn FnMut(StreamEvent<'_>),
) -> StoreResult<()> {
    let mut reader = BufReader::with_capacity(256 * 1024, open_regular_file_nofollow(file)?);
    if skip_bom_and_whitespace(&mut reader)?.is_none() && allow_blank {
        return Ok(());
    }
    run_import(store, reader, Some(cancel), total, on_event)
}

/// Advances `reader` past a UTF-8 byte order mark and leading ASCII whitespace,
/// returning the first significant byte without consuming it, or `None` at end
/// of input.
pub(crate) fn skip_bom_and_whitespace(reader: &mut impl BufRead) -> io::Result<Option<u8>> {
    const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
    if reader.fill_buf()?.starts_with(UTF8_BOM) {
        reader.consume(UTF8_BOM.len());
    }
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        let blank = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let first = buf.get(blank).copied();
        reader.consume(blank);
        if first.is_some() {
            return Ok(first);
        }
    }
}

/// Imports from any reader producing a `conversations.json` array, or one bare
/// conversation object as written by per-chat export tools.
pub fn import_chatgpt_reader<R: Read>(store: &Store, reader: R) -> StoreResult<ImportReport> {
    let mut report = ImportReport::default();
    let reader = BufReader::with_capacity(256 * 1024, reader);
    run_import(store, reader, None, &mut report, &mut |_| {})?;
    if report.imported_messages > 0 {
        store.optimize_fts()?;
    }
    Ok(report)
}

fn open_regular_file_nofollow(path: &Path) -> StoreResult<File> {
    match crate::db::open_regular_file_nofollow(path, None) {
        Ok((file, _)) => Ok(file),
        Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
            let msg = err.to_string();
            if msg.contains("symbolic link") {
                Err(StoreError::Import(format!(
                    "refusing to import symlink file: {}",
                    path.display()
                )))
            } else {
                Err(StoreError::Import(msg))
            }
        }
        Err(err) => Err(StoreError::Io(err)),
    }
}

fn is_conversations_shard_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("conversations") && n.ends_with(".json"))
}

pub(crate) fn collect_input_files(path: &Path) -> StoreResult<Vec<PathBuf>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(StoreError::Import(format!(
            "refusing to import symlink path: {}",
            path.display()
        )));
    }
    if meta.is_file() {
        if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        {
            return Err(StoreError::Import(
                "zip archives are not read directly; unzip the export and import \
                 `conversations.json` (or the extracted folder)"
                    .to_owned(),
            ));
        }
        return Ok(vec![path.to_path_buf()]);
    }
    if !meta.is_dir() {
        return Err(StoreError::Import(format!(
            "import path is neither a regular file nor a directory: {}",
            path.display()
        )));
    }

    let mut files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let p = entry.path();
        if !is_conversations_shard_name(&p) {
            continue;
        }
        let entry_meta = std::fs::symlink_metadata(&p)?;
        if entry_meta.file_type().is_symlink() {
            return Err(StoreError::Import(format!(
                "refusing to import symlink file: {}",
                p.display()
            )));
        }
        if entry_meta.file_type().is_file() {
            files.push(p);
        }
    }
    files.sort();
    if files.is_empty() {
        return Err(StoreError::Import(format!(
            "no conversations*.json files found in {}",
            path.display()
        )));
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

/// Imports every conversation from `reader`, accumulating into `report` so the
/// totals stay accurate even when an error is returned part-way through.
fn run_import(
    store: &Store,
    reader: impl BufRead,
    cancel: Option<&AtomicBool>,
    report: &mut ImportReport,
    on_event: &mut dyn FnMut(StreamEvent<'_>),
) -> StoreResult<()> {
    let cancelled = stream_conversations(reader, cancel, |entry| {
        match entry {
            Entry::Unusable(reason) => {
                report.skipped_invalid += 1;
                on_event(StreamEvent::SkippedInvalid(reason));
            }
            Entry::Conversation(raw) => match import_one(store, &raw)? {
                Outcome::Imported(n, warnings) => {
                    report.imported_conversations += 1;
                    report.imported_messages += n;
                    for warning in warnings {
                        on_event(StreamEvent::Warning(warning));
                    }
                }
                Outcome::SkippedExisting => report.skipped_existing += 1,
                Outcome::Invalid(reason) => {
                    tracing::debug!(%reason, "skipped ChatGPT conversation");
                    report.skipped_invalid += 1;
                    on_event(StreamEvent::SkippedInvalid(
                        match conversation_id_for(&raw) {
                            Some(id) => format!("skipped ChatGPT conversation {id}: {reason}"),
                            None => format!("skipped ChatGPT conversation: {reason}"),
                        },
                    ));
                }
            },
        }
        if report.processed().is_multiple_of(PROGRESS_INTERVAL) {
            on_event(StreamEvent::Progress(report));
        }
        Ok(())
    })?;
    report.cancelled |= cancelled;
    Ok(())
}

struct ValueBudget {
    remaining_values: usize,
    remaining_bytes: usize,
    /// Why the value was refused, which tells an oversized conversation apart from
    /// damaged JSON.
    exceeded: Option<String>,
}

impl ValueBudget {
    const fn new() -> Self {
        Self {
            remaining_values: MAX_CONVERSATION_JSON_VALUES,
            remaining_bytes: MAX_CONVERSATION_TEXT_BYTES,
            exceeded: None,
        }
    }

    const fn for_canvas_call() -> Self {
        Self {
            remaining_values: MAX_CANVAS_JSON_VALUES,
            remaining_bytes: MAX_CONVERSATION_TEXT_BYTES,
            exceeded: None,
        }
    }

    fn exceed<E: de::Error>(&mut self, reason: String) -> E {
        let error = E::custom(&reason);
        self.exceeded = Some(reason);
        error
    }

    fn take_value<E: de::Error>(&mut self) -> Result<(), E> {
        if self.remaining_values == 0 {
            return Err(self.exceed(format!(
                "conversation exceeds maximum JSON value budget ({MAX_CONVERSATION_JSON_VALUES})"
            )));
        }
        self.remaining_values -= 1;
        Ok(())
    }

    fn take_bytes<E: de::Error>(&mut self, len: usize) -> Result<(), E> {
        if len > self.remaining_bytes {
            return Err(self.exceed(format!(
                "conversation exceeds maximum JSON text size ({MAX_CONVERSATION_TEXT_BYTES} bytes)"
            )));
        }
        self.remaining_bytes -= len;
        Ok(())
    }
}

struct BoundedValueSeed<'a> {
    depth: usize,
    budget: &'a mut ValueBudget,
}

impl<'de> DeserializeSeed<'de> for BoundedValueSeed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.budget.take_value()?;
        deserializer.deserialize_any(BoundedValueVisitor {
            depth: self.depth,
            budget: self.budget,
        })
    }
}

struct BoundedValueVisitor<'a> {
    depth: usize,
    budget: &'a mut ValueBudget,
}

impl<'de> Visitor<'de> for BoundedValueVisitor<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any valid JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.budget.take_bytes(v.len())?;
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.budget.take_bytes(v.len())?;
        Ok(Value::String(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        BoundedValueSeed {
            depth: self.depth,
            budget: self.budget,
        }
        .deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if self.depth >= MAX_JSON_NESTING_DEPTH {
            return Err(de::Error::custom(format!(
                "JSON nesting depth exceeds maximum ({MAX_JSON_NESTING_DEPTH})"
            )));
        }
        let mut out = Vec::new();
        while let Some(elem) = seq.next_element_seed(BoundedValueSeed {
            depth: self.depth + 1,
            budget: self.budget,
        })? {
            out.push(elem);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        if self.depth >= MAX_JSON_NESTING_DEPTH {
            return Err(de::Error::custom(format!(
                "JSON nesting depth exceeds maximum ({MAX_JSON_NESTING_DEPTH})"
            )));
        }
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            self.budget.take_bytes(key.len())?;
            if is_raw_value_key(&key) {
                // Kept as an ordinary key here, but expanded without limits when a part of
                // the conversation is read as a value again.
                return Err(self
                    .budget
                    .exceed("conversation uses a reserved JSON key".to_owned()));
            }
            let val = map.next_value_seed(BoundedValueSeed {
                depth: self.depth + 1,
                budget: self.budget,
            })?;
            out.insert(key, val);
        }
        Ok(Value::Object(out))
    }
}

/// One element of an export.
enum Entry {
    Conversation(RawConversation),
    /// Left out, with a human-readable reason.
    Unusable(String),
}

/// Parses one element within strict depth and size budgets. An element of the wrong
/// shape or above the size budgets is unusable on its own; damaged or too deeply
/// nested JSON is an error, because nothing after it can be trusted.
fn parse_entry(json: &[u8], position: u64) -> StoreResult<Entry> {
    let mut budget = ValueBudget::new();
    let mut de = serde_json::Deserializer::from_slice(json);
    let parsed = BoundedValueSeed {
        depth: 0,
        budget: &mut budget,
    }
    .deserialize(&mut de)
    .and_then(|value| de.end().map(|()| value));
    match (parsed, budget.exceeded) {
        (Ok(value), _) => Ok(match RawConversation::deserialize(value) {
            Ok(raw) => Entry::Conversation(raw),
            Err(_) => Entry::Unusable("skipped malformed ChatGPT conversation entry".to_owned()),
        }),
        (Err(_), Some(reason)) => Ok(Entry::Unusable(oversized_entry(json, position, &reason))),
        (Err(e), None) => Err(StoreError::Import(format!(
            "invalid conversations JSON: entry {position}: {e}"
        ))),
    }
}

/// Names a conversation that is too large to parse by its position and, when it can
/// be read without parsing the rest, its title.
fn oversized_entry(json: &[u8], position: u64, reason: &str) -> String {
    #[derive(Deserialize)]
    struct Header<'a> {
        #[serde(borrow, default)]
        title: Option<Cow<'a, str>>,
    }
    let title = serde_json::from_slice::<Header<'_>>(json)
        .ok()
        .and_then(|header| header.title)
        .filter(|title| !title.trim().is_empty())
        .map(|title| format!(" ({})", quoted_title(title.trim())))
        .unwrap_or_default();
    format!("skipped entry {position} of the file{title}: {reason}")
}

/// Copies one conversation at a time out of an export, holding at most
/// [`MAX_CONVERSATION_JSON_BYTES`] of the file in memory.
struct ConversationReader<'c, R> {
    reader: R,
    cancel: Option<&'c AtomicBool>,
    json: Vec<u8>,
}

enum Scanned {
    /// The whole value is in `json`.
    Complete,
    /// The value was read to its end, but is too large to keep.
    TooLarge,
    Cancelled,
}

impl<R: BufRead> ConversationReader<'_, R> {
    /// Reads one JSON value up to its end. Only strings and brackets are followed
    /// here; the parser checks the rest.
    fn read_value(&mut self) -> StoreResult<Scanned> {
        self.json = Vec::new();
        let mut too_large = false;
        let mut depth: u64 = 0;
        let mut in_string = false;
        let mut escaped = false;
        loop {
            if self.is_cancelled() {
                return Ok(Scanned::Cancelled);
            }
            let chunk = self.reader.fill_buf()?;
            if chunk.is_empty() {
                return Err(StoreError::Import(
                    "invalid conversations JSON: the file ends in the middle of a conversation"
                        .to_owned(),
                ));
            }
            let mut end = None;
            for (index, &byte) in chunk.iter().enumerate() {
                if in_string {
                    match byte {
                        _ if escaped => escaped = false,
                        b'\\' => escaped = true,
                        b'"' => in_string = false,
                        _ => {}
                    }
                    continue;
                }
                match byte {
                    b'"' => in_string = true,
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' if depth > 1 => depth -= 1,
                    b'}' | b']' if depth == 1 => {
                        end = Some(index + 1);
                        break;
                    }
                    // A plain value ends in front of the separator.
                    b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n' if depth == 0 => {
                        end = Some(index);
                        break;
                    }
                    _ => {}
                }
            }
            let used = end.unwrap_or(chunk.len());
            if !too_large {
                if self.json.len() + used > MAX_CONVERSATION_JSON_BYTES {
                    too_large = true;
                    self.json = Vec::new();
                } else {
                    self.json.extend_from_slice(&chunk[..used]);
                }
            }
            self.reader.consume(used);
            if end.is_some() {
                return Ok(if too_large {
                    Scanned::TooLarge
                } else {
                    Scanned::Complete
                });
            }
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

/// Calls `callback` for every conversation of an export: an array of them, or one bare
/// object. Returns `true` when `cancel` stopped it.
fn stream_conversations(
    mut reader: impl BufRead,
    cancel: Option<&AtomicBool>,
    mut callback: impl FnMut(Entry) -> StoreResult<()>,
) -> StoreResult<bool> {
    let invalid =
        |what: &str| StoreError::Import(format!("invalid conversations JSON: expected {what}"));
    let is_array = match skip_bom_and_whitespace(&mut reader)? {
        Some(b'[') => {
            reader.consume(1);
            true
        }
        Some(b'{') => false,
        _ => return Err(invalid("a list of conversations")),
    };
    let mut values = ConversationReader {
        reader,
        cancel,
        json: Vec::new(),
    };
    let mut position = 0;
    let mut has_next = true;
    if is_array && skip_bom_and_whitespace(&mut values.reader)? == Some(b']') {
        values.reader.consume(1);
        has_next = false;
    }
    while has_next {
        position += 1;
        let entry = match values.read_value()? {
            Scanned::Cancelled => return Ok(true),
            Scanned::Complete => parse_entry(&values.json, position)?,
            Scanned::TooLarge => Entry::Unusable(format!(
                "skipped entry {position} of the file: conversation is larger than \
                 {MAX_CONVERSATION_JSON_BYTES} bytes"
            )),
        };
        if values.is_cancelled() {
            return Ok(true);
        }
        callback(entry)?;
        if !is_array {
            break;
        }
        match skip_bom_and_whitespace(&mut values.reader)? {
            Some(b',') => {
                values.reader.consume(1);
                skip_bom_and_whitespace(&mut values.reader)?;
            }
            Some(b']') => {
                values.reader.consume(1);
                has_next = false;
            }
            _ => return Err(invalid("`,` or `]` after a conversation")),
        }
    }
    if skip_bom_and_whitespace(&mut values.reader)?.is_some() {
        return Err(StoreError::Import(
            "trailing data after conversations array".to_owned(),
        ));
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Raw (tolerant) export schema
// ---------------------------------------------------------------------------

fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

#[derive(Deserialize, Default)]
struct RawConversation {
    #[serde(default, deserialize_with = "lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    conversation_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    title: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    create_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    update_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    current_node: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    default_model_slug: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    mapping: HashMap<String, RawNode>,
}

#[derive(Deserialize, Default)]
struct RawNode {
    #[serde(default, deserialize_with = "lenient")]
    parent: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    children: Vec<String>,
    #[serde(default, deserialize_with = "lenient")]
    message: Option<RawMessage>,
}

#[derive(Deserialize, Default)]
struct RawAuthor {
    #[serde(default, deserialize_with = "lenient")]
    role: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    name: Option<String>,
}

#[derive(Deserialize, Default)]
struct RawMessage {
    #[serde(default, deserialize_with = "lenient")]
    author: RawAuthor,
    #[serde(default, deserialize_with = "lenient")]
    create_time: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    recipient: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    channel: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    metadata: Option<Value>,
}

// ---------------------------------------------------------------------------
// Deterministic identifiers
// ---------------------------------------------------------------------------

/// Derives a stable UUID from `(kind, a, b)` using 128-bit FNV-1a.
///
/// This only needs to be deterministic and collision-resistant enough for
/// identifier derivation within one user's archive; it is not a security hash.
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
    // Final avalanche so trailing-byte differences reach every output byte.
    h ^= h >> 67;
    h = h.wrapping_mul(PRIME);
    h ^= h >> 59;
    uuid::Builder::from_custom_bytes(h.to_be_bytes()).into_uuid()
}

/// Identifier for an imported conversation. It is always foreign, also if the file names
/// one that Shale could have created.
fn conversation_id_for(raw: &RawConversation) -> Option<ConversationId> {
    let key = raw
        .conversation_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| raw.id.as_deref().filter(|s| !s.trim().is_empty()))?;
    Some(match Uuid::parse_str(key.trim()) {
        Ok(u) => ConversationId::from_uuid(u).to_foreign(),
        Err(_) => ConversationId::from_uuid(derive_uuid("chatgpt-conversation", key, "")),
    })
}

// ---------------------------------------------------------------------------
// Conversion
// ---------------------------------------------------------------------------

enum Outcome {
    /// Number of stored messages, and warnings about content that was left out.
    Imported(u64, Vec<String>),
    SkippedExisting,
    Invalid(String),
}

fn import_one(store: &Store, raw: &RawConversation) -> StoreResult<Outcome> {
    let Some(conv_id) = conversation_id_for(raw) else {
        return Ok(Outcome::Invalid("conversation has no id".into()));
    };
    if store.with_read_conn(|conn| imported_conversation_exists_tx(conn, conv_id))? {
        return Ok(Outcome::SkippedExisting);
    }

    let (mut tree, warnings) = match convert(raw, conv_id, false) {
        Ok(converted) => converted,
        Err(reason) => return Ok(Outcome::Invalid(reason)),
    };

    let written = store.with_tx(|tx| {
        if imported_conversation_exists_tx(tx, conv_id)? {
            return Ok(None);
        }
        // Node ids copied between conversations (shared/forked chats) would
        // collide on the unique message id: fall back to derived ids.
        let mut collides = false;
        for msg in tree.all_messages() {
            if imported_message_exists_tx(tx, msg.id)? {
                collides = true;
                break;
            }
        }
        if collides {
            tree = match convert(raw, conv_id, true) {
                Ok((t, _)) => t,
                Err(reason) => return Ok(Some(Err(reason))),
            };
        }

        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        insert_conversation_tx(tx, tree.conversation())?;
        for m in &messages {
            insert_message_tx(tx, m)?;
        }
        insert_branch_choices_tx(tx, &tree)?;
        Ok(Some(Ok(messages.len() as u64)))
    });

    match written {
        Ok(None) => Ok(Outcome::SkippedExisting),
        Ok(Some(Ok(n))) => Ok(Outcome::Imported(n, warnings)),
        Ok(Some(Err(reason))) => Ok(Outcome::Invalid(reason)),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, msg)))
            if e.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Ok(Outcome::Invalid(format!(
                "constraint violation: {}",
                msg.unwrap_or_default()
            )))
        }
        Err(e) => Err(e),
    }
}

/// Internal result returned by [`import_chatgpt_in_tx`] for the universal importer.
pub(crate) struct ChatGptTxReport {
    pub imported_conversations: u64,
    pub imported_messages: u64,
    pub skipped: u64,
}

/// Streams a ChatGPT JSON export slice inside an existing SQLite transaction
/// with a hard cumulative message bound so oversized or truncated exports roll
/// back atomically. `on_warning` receives every non-fatal warning.
pub(crate) fn import_chatgpt_in_tx(
    tx: &rusqlite::Transaction<'_>,
    bytes: &[u8],
    skip_existing: bool,
    max_messages: usize,
    existing_messages: u64,
    on_warning: &mut dyn FnMut(String),
) -> StoreResult<ChatGptTxReport> {
    let mut report = ChatGptTxReport {
        imported_conversations: 0,
        imported_messages: 0,
        skipped: 0,
    };
    let mut already_stored: u64 = 0;
    let max_messages_u64 = u64::try_from(max_messages).unwrap_or(u64::MAX);

    let process_entry = |entry: Entry| -> StoreResult<()> {
        let raw = match entry {
            Entry::Conversation(raw) => raw,
            Entry::Unusable(reason) => {
                report.skipped += 1;
                on_warning(reason);
                return Ok(());
            }
        };

        let Some(orig_conv_id) = conversation_id_for(&raw) else {
            report.skipped += 1;
            on_warning("skipped ChatGPT conversation without id".to_owned());
            return Ok(());
        };

        let (conv_id, force_derived_ids) = if imported_conversation_exists_tx(tx, orig_conv_id)? {
            if skip_existing {
                report.skipped += 1;
                already_stored += 1;
                return Ok(());
            }
            (ConversationId::new_foreign(), true)
        } else {
            (orig_conv_id, false)
        };

        let (mut tree, content_warnings) = match convert(&raw, conv_id, force_derived_ids) {
            Ok(converted) => converted,
            Err(reason) => {
                report.skipped += 1;
                on_warning(format!(
                    "skipped ChatGPT conversation {orig_conv_id}: {reason}"
                ));
                return Ok(());
            }
        };

        let msg_count = tree.len() as u64;
        if existing_messages
            .saturating_add(report.imported_messages)
            .saturating_add(msg_count)
            > max_messages_u64
        {
            return Err(StoreError::Import(format!(
                "import exceeds maximum allowed message count of {max_messages}"
            )));
        }

        if !force_derived_ids {
            let mut collides = false;
            for msg in tree.all_messages() {
                if imported_message_exists_tx(tx, msg.id)? {
                    collides = true;
                    break;
                }
            }
            if collides {
                tree = match convert(&raw, conv_id, true) {
                    Ok((t, _)) => t,
                    Err(reason) => {
                        report.skipped += 1;
                        on_warning(format!(
                            "skipped ChatGPT conversation {orig_conv_id}: {reason}"
                        ));
                        return Ok(());
                    }
                };
            }
        }

        let mut messages: Vec<&Message> = tree.all_messages().collect();
        messages.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        insert_conversation_tx(tx, tree.conversation())?;
        for m in &messages {
            insert_message_tx(tx, m)?;
        }
        insert_branch_choices_tx(tx, &tree)?;
        report.imported_conversations += 1;
        report.imported_messages += messages.len() as u64;
        for warning in content_warnings {
            on_warning(warning);
        }
        Ok(())
    };

    stream_conversations(bytes, None, process_entry)?;

    if already_stored > 0 {
        on_warning(already_stored_warning(already_stored));
    }
    Ok(report)
}

struct Kept {
    role: Role,
    text: String,
    model: Option<String>,
    time_micros: Option<i64>,
    attachments: Vec<RawAttachment>,
    /// Content that could not be imported in full, reported as a warning.
    omission: Option<Omission>,
}

/// Why a kept message is missing part of what ChatGPT showed.
#[derive(Clone, Copy)]
enum Omission {
    GeneratedImages(usize),
    PartialCanvasEdit,
    UnreadableCanvas,
}

struct RawAttachment {
    name: String,
    mime_type: String,
    size_bytes: u64,
}

enum Class {
    Keep(Kept),
    /// Dropped from the tree, but its text is reasoning for the next assistant answer.
    Thoughts(String),
    /// Dropped tool call, counted so that the user learns about it.
    ToolCall,
    Drop,
}

fn secs_to_micros(secs: f64) -> Option<i64> {
    if secs.is_finite() && (0.0..1.0e12).contains(&secs) {
        Some((secs * 1_000_000.0).round() as i64)
    } else {
        None
    }
}

/// Removes ChatGPT citation/entity markers (`U+E200 … U+E201`) and any stray
/// private-use characters in `U+E200..=U+E2FF`.
fn strip_markers(text: &str) -> String {
    const OPEN: char = '\u{E200}';
    const CLOSE: char = '\u{E201}';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len_utf8()..];
        match after.find(CLOSE) {
            Some(end) => rest = &after[end + CLOSE.len_utf8()..],
            None => {
                // No later marker is closed either, so do not search the rest again for
                // each of them. The filter below removes them.
                rest = after;
                break;
            }
        }
    }
    out.push_str(rest);
    out.retain(|c| !('\u{E200}'..='\u{E2FF}').contains(&c));
    out
}

fn format_code_block(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let text = obj.get("text").and_then(Value::as_str)?;
    if text.trim().is_empty() {
        return None;
    }
    let lang = obj
        .get("language")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty() && *l != "unknown")
        .unwrap_or("");
    Some(format!("```{lang}\n{text}\n```"))
}

fn format_tether_quote(obj: &serde_json::Map<String, Value>) -> Option<String> {
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut out = String::new();
    if let Some(body) = text {
        for (i, line) in body.lines().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str("> ");
            out.push_str(line);
        }
    }
    let source = match (title, url) {
        (Some(t), Some(u)) => Some(format!("[{t}]({u})")),
        (Some(t), None) => Some(t.to_owned()),
        (None, Some(u)) => Some(u.to_owned()),
        (None, None) => None,
    };
    if let Some(src) = source {
        if !out.is_empty() {
            out.push_str("\n— ");
        }
        out.push_str(&src);
    }
    (!out.is_empty()).then_some(out)
}

fn content_text(content: &Value, assistant_code_visible: bool) -> Option<String> {
    let ctype = content
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    match ctype {
        "text" | "multimodal_text" => {
            if let Some(parts) = content.get("parts").and_then(Value::as_array) {
                let mut pieces: Vec<String> = Vec::new();
                for part in parts {
                    match part {
                        Value::String(s) if !s.is_empty() => pieces.push(s.clone()),
                        Value::Object(o) => {
                            let part_type = o.get("content_type").and_then(Value::as_str);
                            match part_type {
                                Some("image_asset_pointer") => {
                                    pieces.push("*[image omitted]*".to_owned());
                                }
                                Some("audio_transcription" | "text") | None => {
                                    if let Some(t) = o
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        pieces.push(t.to_owned());
                                    }
                                }
                                Some("tether_quote") => {
                                    if let Some(q) = format_tether_quote(o) {
                                        pieces.push(q);
                                    }
                                }
                                Some("code") => {
                                    if let Some(block) = format_code_block(o) {
                                        pieces.push(block);
                                    }
                                }
                                Some("execution_output") => {
                                    if let Some(t) = o
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        pieces.push(format!("```\n{t}\n```"));
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }
                Some(pieces.join("\n"))
            } else {
                content
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }
        }
        "code" if assistant_code_visible => content.as_object().and_then(format_code_block),
        "execution_output" => {
            let text = content.get("text").and_then(Value::as_str)?;
            if text.trim().is_empty() {
                None
            } else {
                Some(format!("```\n{text}\n```"))
            }
        }
        "tether_quote" => content.as_object().and_then(format_tether_quote),
        _ => None,
    }
}

fn thoughts_text(content: &Value) -> Option<String> {
    let thoughts = content.get("thoughts")?.as_array()?;
    let entries: Vec<String> = thoughts
        .iter()
        .filter_map(|t| {
            let summary = t
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let body = t
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (summary, body) {
                (Some(s), Some(b)) if s == b => Some(b.to_owned()),
                (Some(s), Some(b)) => Some(format!("{s}\n{b}")),
                (Some(s), None) => Some(s.to_owned()),
                (None, Some(b)) => Some(b.to_owned()),
                (None, None) => None,
            }
        })
        .collect();
    if entries.is_empty() {
        None
    } else {
        Some(entries.join("\n\n"))
    }
}

fn extract_attachments(meta: Option<&Value>) -> Vec<RawAttachment> {
    meta.and_then(|m| m.get("attachments"))
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|a| {
                    let obj = a.as_object()?;
                    let name = obj
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("attachment")
                        .to_owned();
                    Some(RawAttachment {
                        name,
                        mime_type: obj
                            .get("mime_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/octet-stream")
                            .to_owned(),
                        size_bytes: obj
                            .get("size")
                            .or_else(|| obj.get("size_bytes"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn format_attachment_placeholder(attachments: &[RawAttachment]) -> String {
    let names: Vec<&str> = attachments.iter().map(|a| a.name.as_str()).collect();
    if names.len() == 1 {
        format!("*[attachment: {}]*", names[0])
    } else {
        format!("*[attachments: {}]*", names.join(", "))
    }
}

const CANVAS_CREATE: &str = "canmore.create_textdoc";
const CANVAS_UPDATE: &str = "canmore.update_textdoc";

/// Tools that attach page scans or screenshots of sources they read. Their
/// image parts are tool output rather than images generated for the user.
const SOURCE_READING_TOOLS: [&str; 5] = [
    "browser",
    "file_search",
    "myfiles_browser",
    "web",
    "web.run",
];

/// Display name and fence language of a Canvas document.
#[derive(Clone)]
struct CanvasIdentity {
    name: String,
    language: String,
}

/// Returns the raw payload of a Canvas tool call, which is stored either as a
/// `code` node (`text`) or as a `text` node (`parts`).
fn canvas_payload_text(content: &Value) -> String {
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    content
        .get("parts")
        .and_then(Value::as_array)
        .map(|parts| parts.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// Decodes the JSON arguments of a Canvas tool call. The surrounding conversation
/// counted them as one string, so they need limits of their own.
fn parse_canvas_payload(raw: &str) -> Option<Value> {
    let mut budget = ValueBudget::for_canvas_call();
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let payload = BoundedValueSeed {
        depth: 0,
        budget: &mut budget,
    }
    .deserialize(&mut deserializer)
    .ok()?;
    deserializer.end().ok()?;
    Some(payload)
}

fn canvas_identity(payload: &Value, inherited: Option<&CanvasIdentity>) -> CanvasIdentity {
    CanvasIdentity {
        name: match (payload.get("name").and_then(Value::as_str), inherited) {
            (Some(name), _) => clean_document_name(name),
            (None, Some(known)) => known.name.clone(),
            (None, None) => clean_document_name(""),
        },
        language: match (payload.get("type").and_then(Value::as_str), inherited) {
            (Some(document_type), _) => language_for_document_type(document_type),
            (None, Some(known)) => known.language.clone(),
            (None, None) => "text".to_owned(),
        },
    }
}

/// Finds the document that the update node `key` edits. Update calls do not name
/// it, so this is the nearest `create_textdoc` call above the node. `memo` keeps
/// long chains of updates linear in the number of nodes.
fn edited_canvas<'a>(
    mapping: &'a HashMap<String, RawNode>,
    key: &'a str,
    memo: &mut HashMap<&'a str, Option<CanvasIdentity>>,
) -> Option<CanvasIdentity> {
    let mut passed: Vec<&str> = Vec::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut cursor = Some(key);
    let mut found = None;
    while let Some(current) = cursor {
        if let Some(known) = memo.get(current) {
            found = known.clone();
            break;
        }
        // A repeated node means that the parent links are cyclic.
        if !visited.insert(current) {
            break;
        }
        passed.push(current);
        let Some(node) = mapping.get(current) else {
            break;
        };
        if let Some(message) = node.message.as_ref()
            && message.recipient.as_deref() == Some(CANVAS_CREATE)
        {
            found = message
                .content
                .as_ref()
                .and_then(|c| parse_canvas_payload(&canvas_payload_text(c)))
                .map(|payload| canvas_identity(&payload, None));
            break;
        }
        cursor = node.parent.as_deref();
    }
    for node_key in passed {
        memo.insert(node_key, found.clone());
    }
    found
}

/// Renders a Canvas tool call as message text. Returns `None` for an empty call.
fn canvas_text(
    content: &Value,
    inherited: Option<&CanvasIdentity>,
    edit_numbers: &mut EditNumbers,
) -> Option<(String, Option<Omission>)> {
    let raw = canvas_payload_text(content);
    if raw.trim().is_empty() {
        return None;
    }
    let Some(payload) = parse_canvas_payload(&raw).filter(Value::is_object) else {
        // An interrupted generation leaves truncated JSON: keep the text as is.
        let CanvasIdentity { name, .. } = canvas_identity(&Value::Null, inherited);
        let name = edit_numbers.shown_name(name);
        return Some((
            format!("*[canvas: {name}]*\n\n{}", fenced("text", &raw)),
            Some(Omission::UnreadableCanvas),
        ));
    };
    let CanvasIdentity { name, language } = canvas_identity(&payload, inherited);
    let name = edit_numbers.shown_name(name);

    let updates: Vec<(&str, &str)> = payload
        .get("updates")
        .and_then(Value::as_array)
        .map(|updates| {
            updates
                .iter()
                .filter_map(|u| {
                    Some((
                        u.get("pattern").and_then(Value::as_str).unwrap_or(""),
                        u.get("replacement").and_then(Value::as_str)?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    // ChatGPT rewrites a whole document with a single match-everything update.
    let full_body = match (
        payload.get("content").and_then(Value::as_str),
        updates.as_slice(),
    ) {
        (Some(body), _) => Some(body),
        (None, [(".*", replacement)]) => Some(*replacement),
        _ => None,
    };

    if let Some(body) = full_body.filter(|b| !b.trim().is_empty()) {
        return Some((render_document("Canvas", &name, &language, body), None));
    }
    if full_body.is_none() && !updates.is_empty() {
        // Other patterns are Python regular expressions over a document state
        // that the export does not contain, so only the new text is kept.
        let replacements: Vec<&str> = updates.iter().map(|(_, text)| *text).collect();
        return Some((
            render_partial_edit("Canvas", &name, &language, &replacements, edit_numbers),
            Some(Omission::PartialCanvasEdit),
        ));
    }
    Some((
        format!("*[canvas: {name}]*"),
        Some(Omission::UnreadableCanvas),
    ))
}

/// Counts the images that a tool node generated for the user.
fn generated_image_count(author: &RawAuthor, content: &Value) -> usize {
    let reads_sources = author
        .name
        .as_deref()
        .is_some_and(|name| SOURCE_READING_TOOLS.contains(&name));
    if author.role.as_deref() != Some("tool") || reads_sources {
        return 0;
    }
    content
        .get("parts")
        .and_then(Value::as_array)
        .map_or(0, |parts| {
            parts
                .iter()
                .filter(|part| {
                    part.get("content_type").and_then(Value::as_str) == Some("image_asset_pointer")
                })
                .count()
        })
}

/// `edited_canvas` identifies the document changed by a Canvas update node.
fn classify(
    msg: &RawMessage,
    default_model: Option<&str>,
    edited_canvas: Option<&CanvasIdentity>,
    edit_numbers: &mut EditNumbers,
) -> Class {
    let Some(content) = msg.content.as_ref() else {
        return Class::Drop;
    };
    let role_str = msg.author.role.as_deref().unwrap_or("");
    let ctype = content
        .get("content_type")
        .and_then(Value::as_str)
        .unwrap_or("text");
    let meta = msg.metadata.as_ref();

    if role_str == "assistant" && ctype == "thoughts" {
        return thoughts_text(&strip_markers_value(content)).map_or(Class::Drop, Class::Thoughts);
    }
    if role_str == "assistant" && ctype == "reasoning_recap" {
        return content
            .get("content")
            .and_then(Value::as_str)
            .map(strip_markers)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map_or(Class::Drop, Class::Thoughts);
    }

    let hidden = meta
        .and_then(|m| m.get("is_visually_hidden_from_conversation"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if hidden {
        return Class::Drop;
    }

    // Canvas calls and generated images are tool traffic, but the user saw their
    // result as part of the answer. This runs before the recipient and channel
    // checks below, which drop tool traffic.
    let assistant_model = || {
        meta.and_then(|m| m.get("model_slug"))
            .and_then(Value::as_str)
            .filter(|s| s.len() <= MAX_MODEL_NAME_BYTES)
            .or(default_model)
            .map(str::to_owned)
    };
    let is_canvas_call = role_str == "assistant"
        && matches!(
            msg.recipient.as_deref(),
            Some(CANVAS_CREATE | CANVAS_UPDATE)
        );
    let image_count = generated_image_count(&msg.author, content);
    let embedded = if is_canvas_call {
        canvas_text(content, edited_canvas, edit_numbers)
    } else if image_count > 0 {
        Some((
            vec!["*[generated image omitted]*"; image_count].join("\n"),
            Some(Omission::GeneratedImages(image_count)),
        ))
    } else {
        None
    };
    if let Some((text, omission)) = embedded {
        return Class::Keep(Kept {
            role: Role::Assistant,
            text: strip_markers(&text),
            model: assistant_model(),
            time_micros: msg.create_time.and_then(secs_to_micros),
            attachments: Vec::new(),
            omission,
        });
    }

    let role = match role_str {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        _ => return Class::Drop,
    };

    let recipient_visible = msg
        .recipient
        .as_deref()
        .is_none_or(|r| r.is_empty() || r == "all");
    if role == Role::Assistant && !recipient_visible {
        return Class::ToolCall;
    }
    match msg.channel.as_deref() {
        Some("analysis") if role == Role::Assistant => {
            return content_text(content, false)
                .map(|t| strip_markers(&t))
                .filter(|t| !t.trim().is_empty())
                .map_or(Class::Drop, Class::Thoughts);
        }
        Some("commentary") => return Class::Drop,
        _ => {}
    }

    let attachments = extract_attachments(meta);

    let raw_text = content_text(content, role == Role::Assistant)
        .map(|t| strip_markers(&t))
        .unwrap_or_default();
    let text = if raw_text.trim().is_empty() {
        if attachments.is_empty() {
            return Class::Drop;
        }
        format_attachment_placeholder(&attachments)
    } else {
        raw_text
    };

    let model = if role == Role::Assistant {
        assistant_model()
    } else {
        None
    };

    Class::Keep(Kept {
        role,
        text,
        model,
        time_micros: msg.create_time.and_then(secs_to_micros),
        attachments,
        omission: None,
    })
}

/// Summarizes the omissions of one conversation, at most one line per kind.
fn omission_warnings<'a>(
    conversation: &Conversation,
    kept: impl Iterator<Item = &'a Kept>,
    dropped_tool_calls: usize,
) -> Vec<String> {
    let (mut images, mut partial_edits, mut unreadable) = (0usize, 0usize, 0usize);
    for omission in kept.filter_map(|k| k.omission) {
        match omission {
            Omission::GeneratedImages(count) => images += count,
            Omission::PartialCanvasEdit => partial_edits += 1,
            Omission::UnreadableCanvas => unreadable += 1,
        }
    }
    [
        (images, "generated image(s) omitted"),
        (
            partial_edits,
            "partial canvas edit(s) imported as changed text only",
        ),
        (
            unreadable,
            "canvas document(s) without readable document content",
        ),
        (
            dropped_tool_calls,
            "tool call(s) and their output not imported",
        ),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, what)| conversation_warning("ChatGPT", conversation, &format!("{count} {what}")))
    .collect()
}

/// Iteratively strips ChatGPT private-use markers from all string leaves in
/// `root` without call-stack recursion. Subtrees deeper than
/// [`MAX_JSON_NESTING_DEPTH`] are truncated to `Value::Null`.
fn strip_markers_value(root: &Value) -> Value {
    enum Frame<'a> {
        Array {
            iter: std::slice::Iter<'a, Value>,
            out: Vec<Value>,
        },
        Object {
            iter: serde_json::map::Iter<'a>,
            out: serde_json::Map<String, Value>,
            pending_key: Option<String>,
        },
    }

    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut current: Option<&Value> = Some(root);

    loop {
        let produced = if let Some(val) = current.take() {
            match val {
                Value::Null => Value::Null,
                Value::Bool(b) => Value::Bool(*b),
                Value::Number(n) => Value::Number(n.clone()),
                Value::String(s) => Value::String(strip_markers(s)),
                Value::Array(items) => {
                    if stack.len() >= MAX_JSON_NESTING_DEPTH {
                        Value::Null
                    } else {
                        stack.push(Frame::Array {
                            iter: items.iter(),
                            out: Vec::with_capacity(items.len()),
                        });
                        continue;
                    }
                }
                Value::Object(map) => {
                    if stack.len() >= MAX_JSON_NESTING_DEPTH {
                        Value::Null
                    } else {
                        stack.push(Frame::Object {
                            iter: map.iter(),
                            out: serde_json::Map::with_capacity(map.len()),
                            pending_key: None,
                        });
                        continue;
                    }
                }
            }
        } else {
            match stack.last_mut() {
                None => return Value::Null,
                Some(Frame::Array { iter, .. }) => {
                    if let Some(next_val) = iter.next() {
                        current = Some(next_val);
                        continue;
                    }
                    match stack.pop() {
                        Some(Frame::Array { out, .. }) => Value::Array(out),
                        _ => Value::Null,
                    }
                }
                Some(Frame::Object {
                    iter, pending_key, ..
                }) => {
                    if let Some((k, next_val)) = iter.next() {
                        *pending_key = Some(k.clone());
                        current = Some(next_val);
                        continue;
                    }
                    match stack.pop() {
                        Some(Frame::Object { out, .. }) => Value::Object(out),
                        _ => Value::Null,
                    }
                }
            }
        };

        match stack.last_mut() {
            None => return produced,
            Some(Frame::Array { out, .. }) => out.push(produced),
            Some(Frame::Object {
                out, pending_key, ..
            }) => {
                if let Some(key) = pending_key.take() {
                    out.insert(key, produced);
                }
            }
        }
    }
}

fn micros_to_dt(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or(DateTime::UNIX_EPOCH)
}

/// Converts one raw conversation into a validated [`ConversationTree`] plus
/// warnings about content that could not be imported in full.
///
/// With `derived_ids` every node id is hashed (instead of reusing UUID node
/// ids) to avoid collisions with messages of other conversations.
fn convert(
    raw: &RawConversation,
    conv_id: ConversationId,
    derived_ids: bool,
) -> Result<(ConversationTree, Vec<String>), String> {
    let mapping = &raw.mapping;
    if mapping.is_empty() {
        return Err("empty mapping".into());
    }
    if mapping.len() > MAX_CONVERSATION_NODES {
        return Err(format!(
            "mapping exceeds maximum node count ({MAX_CONVERSATION_NODES})"
        ));
    }
    let hop_cap = mapping.len() + 1;
    let default_model = raw
        .default_model_slug
        .as_deref()
        .filter(|s| !s.is_empty() && s.len() <= MAX_MODEL_NAME_BYTES);

    // 1. Original traversal order (pre-order over `children` arrays) so sibling
    //    order matches ChatGPT even across dropped intermediate nodes.
    let mut roots: Vec<&str> = mapping
        .iter()
        .filter(|(_, n)| n.parent.as_deref().is_none_or(|p| !mapping.contains_key(p)))
        .map(|(k, _)| k.as_str())
        .collect();
    roots.sort_unstable();
    let mut all_keys: Vec<&str> = mapping.keys().map(String::as_str).collect();
    all_keys.sort_unstable();
    let mut visit_index: HashMap<&str, usize> = HashMap::with_capacity(mapping.len());
    for start in roots.into_iter().chain(all_keys) {
        if visit_index.contains_key(start) {
            continue;
        }
        let mut stack = vec![start];
        while let Some(key) = stack.pop() {
            if visit_index.contains_key(key) {
                continue;
            }
            visit_index.insert(key, visit_index.len());
            if let Some(node) = mapping.get(key) {
                for child in node.children.iter().rev() {
                    if let Some((ck, _)) = mapping.get_key_value(child.as_str()) {
                        stack.push(ck.as_str());
                    }
                }
            }
        }
    }

    // 2. Classify every node, in that order so that edit numbers follow it.
    let mut kept: HashMap<&str, Kept> = HashMap::new();
    let mut thoughts: HashMap<&str, String> = HashMap::new();
    let mut canvas_memo: HashMap<&str, Option<CanvasIdentity>> = HashMap::new();
    let mut edit_numbers = EditNumbers::default();
    let mut dropped_tool_calls = 0usize;
    let mut ordered_keys: Vec<&str> = visit_index.keys().copied().collect();
    ordered_keys.sort_unstable_by_key(|key| visit_index[key]);
    for key in ordered_keys {
        let Some(msg) = mapping[key].message.as_ref() else {
            continue;
        };
        let edited = (msg.recipient.as_deref() == Some(CANVAS_UPDATE))
            .then(|| edited_canvas(mapping, key, &mut canvas_memo))
            .flatten();
        match classify(msg, default_model, edited.as_ref(), &mut edit_numbers) {
            Class::Keep(k) => {
                kept.insert(key, k);
            }
            Class::Thoughts(t) => {
                thoughts.insert(key, t);
            }
            Class::ToolCall => dropped_tool_calls += 1,
            Class::Drop => {}
        }
    }
    if kept.is_empty() {
        return Err("no visible messages".into());
    }

    // 3. Re-parent through dropped nodes; collect reasoning along the way.
    //    Returns (nearest kept ancestor, dropped nodes passed, innermost first).
    let resolve = |start: Option<&str>| -> (Option<&str>, Vec<&str>) {
        let mut passed = Vec::new();
        let mut visited: HashSet<&str> = HashSet::new();
        let mut cursor = start;
        for _ in 0..hop_cap {
            let Some(key) = cursor else {
                return (None, passed);
            };
            let Some((k, node)) = mapping.get_key_value(key) else {
                return (None, passed);
            };
            if !visited.insert(k.as_str()) {
                return (None, passed);
            }
            if kept.contains_key(k.as_str()) {
                return (Some(k.as_str()), passed);
            }
            passed.push(k.as_str());
            cursor = node.parent.as_deref();
        }
        (None, passed)
    };

    let active_leaf = raw.current_node.as_deref().and_then(|cur| {
        if kept.contains_key(cur) {
            Some(cur)
        } else {
            resolve(Some(cur)).0
        }
    });
    let mut kept_parent: HashMap<&str, Option<&str>> = HashMap::with_capacity(kept.len());
    let mut reasoning: HashMap<&str, String> = HashMap::new();
    let mut reasoning_bytes: usize = 0;
    for (&key, k) in &kept {
        let (parent, passed) = resolve(mapping[key].parent.as_deref());
        kept_parent.insert(key, parent);
        if k.role == Role::Assistant {
            let text: Vec<&str> = passed
                .iter()
                .rev()
                .filter_map(|p| thoughts.get(p).map(String::as_str))
                .collect();
            if !text.is_empty() {
                // Every reply below the same thoughts gets its own copy, so many
                // replies below long thoughts would multiply the text.
                let bytes: usize = text.iter().map(|part| part.len()).sum();
                reasoning_bytes = reasoning_bytes.saturating_add(bytes);
                if reasoning_bytes > MAX_CONVERSATION_TEXT_BYTES {
                    return Err(format!(
                        "its replies repeat more than {MAX_CONVERSATION_TEXT_BYTES} bytes of reasoning"
                    ));
                }
                reasoning.insert(key, text.join("\n\n"));
            }
        }
    }

    // 4. Kept-tree adjacency, siblings ordered by original traversal order.
    let mut children: HashMap<Option<&str>, Vec<&str>> = HashMap::new();
    for (&key, &parent) in &kept_parent {
        children.entry(parent).or_default().push(key);
    }
    for list in children.values_mut() {
        list.sort_by_key(|k| visit_index.get(k).copied().unwrap_or(usize::MAX));
    }

    // 5. Timestamps: strictly increasing among siblings, children after parents.
    let min_msg_time = kept.values().filter_map(|k| k.time_micros).min();
    let base_root = raw
        .create_time
        .and_then(secs_to_micros)
        .or(min_msg_time)
        .or_else(|| raw.update_time.and_then(secs_to_micros))
        .unwrap_or_else(|| Utc::now().timestamp_micros());
    let mut times: HashMap<&str, i64> = HashMap::with_capacity(kept.len());
    let mut queue: std::collections::VecDeque<Option<&str>> = std::collections::VecDeque::new();
    queue.push_back(None);
    while let Some(parent) = queue.pop_front() {
        let parent_time = parent.and_then(|p| times.get(p).copied());
        let mut last_sibling: Option<i64> = None;
        for &key in children.get(&parent).map_or(&[][..], Vec::as_slice) {
            let own = kept[key].time_micros;
            let mut t = match parent_time {
                Some(pt) => own.unwrap_or(pt + 1).max(pt + 1),
                None => own.unwrap_or(base_root),
            };
            if let Some(prev) = last_sibling {
                t = t.max(prev + 1);
            }
            last_sibling = Some(t);
            times.insert(key, t);
            queue.push_back(Some(key));
        }
    }
    if times.len() != kept.len() {
        return Err("cyclic parent references".into());
    }

    // 6. Identifiers.
    let message_id = |key: &str| -> MessageId {
        if !derived_ids && let Ok(u) = Uuid::parse_str(key) {
            return MessageId::from_uuid(u).to_foreign();
        }
        MessageId::from_uuid(derive_uuid("chatgpt-message", &conv_id.to_string(), key))
    };

    // 7. Messages, in deterministic order.
    let mut keys: Vec<&str> = kept.keys().copied().collect();
    keys.sort_by_key(|k| (times[k], visit_index.get(k).copied().unwrap_or(usize::MAX)));
    let mut messages: Vec<Message> = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(k) = kept.get_mut(key) else {
            continue;
        };
        // Moved rather than copied, because one conversation can hold a lot of text.
        let content = std::mem::take(&mut k.text);
        let id = message_id(key);
        let attachments = k
            .attachments
            .iter()
            .enumerate()
            .map(|(i, a)| Attachment {
                id: AttachmentId::from_uuid(derive_uuid(
                    "chatgpt-attachment",
                    &id.to_string(),
                    &i.to_string(),
                )),
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                kind: if a.mime_type.starts_with("image/") {
                    AttachmentKind::Image
                } else {
                    AttachmentKind::File
                },
                size_bytes: a.size_bytes,
                path: None,
                data_base64: None,
                blob_sha256: None,
            })
            .collect();
        messages.push(Message {
            id,
            conversation_id: conv_id,
            parent_id: kept_parent[key].flatten_id(&message_id),
            role: k.role,
            content,
            reasoning: reasoning.remove(key),
            reasoning_origin: None,
            model_id: k.model.clone(),
            provider_id: (k.role == Role::Assistant).then_some(ProviderKind::OpenAi),
            attachments,
            tool_calls: Vec::new(),
            citations: Vec::new(),
            usage: None,
            latency: None,
            pricing: None,
            created_at: micros_to_dt(times[key]),
            status: MessageStatus::Complete,
            error_kind: None,
            fallback_from_model: None,
            outside_origins: None,
        });
    }

    // 8. Conversation header.
    let min_time = times.values().copied().min().unwrap_or(0);
    let max_time = times.values().copied().max().unwrap_or(0);
    let title = raw
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == Role::User)
                .map(|m| truncate_title(&m.content))
                .filter(|t| !t.is_empty())
        })
        .unwrap_or_else(|| "Untitled".to_owned());

    let conversation = Conversation {
        id: conv_id,
        title,
        folder_id: None,
        folder_context: None,
        pinned: false,
        archived: false,
        tags: Vec::new(),
        preset_id: None,
        model_binding: None,
        model_params: None,
        created_at: micros_to_dt(raw.create_time.and_then(secs_to_micros).unwrap_or(min_time)),
        updated_at: micros_to_dt(raw.update_time.and_then(secs_to_micros).unwrap_or(max_time)),
        active_leaf: active_leaf.map(&message_id),
    };
    let warnings = omission_warnings(&conversation, kept.values(), dropped_tool_calls);

    let mut tree =
        ConversationTree::from_messages(conversation, messages).map_err(|e| e.to_string())?;
    tree.clamp_future_timestamps(Utc::now());
    extend_active_path_to_leaf(&mut tree).map_err(|e| e.to_string())?;
    Ok((tree, warnings))
}

/// Moves the active leaf of an imported tree down to a message without replies.
///
/// An export can name a message in the middle of the tree as current: directly,
/// or because the current node was hidden and resolved to its nearest visible
/// ancestor. Shale shows only the path that ends at the active leaf, so every
/// reply below such a message would look missing after the import.
pub(crate) fn extend_active_path_to_leaf(tree: &mut ConversationTree) -> CoreResult<()> {
    if let Some(active) = tree.conversation().active_leaf
        && !tree.children_of(Some(active)).is_empty()
    {
        tree.switch_to_branch(active)?;
    }
    Ok(())
}

/// Maps an optional kept-parent key to its [`MessageId`].
trait FlattenId {
    fn flatten_id(self, f: &impl Fn(&str) -> MessageId) -> Option<MessageId>;
}

impl FlattenId for Option<&str> {
    fn flatten_id(self, f: &impl Fn(&str) -> MessageId) -> Option<MessageId> {
        self.map(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_citation_markers_and_stray_private_use_chars() {
        assert_eq!(strip_markers("a \u{E200}cite\u{E202}turn0\u{E201}b"), "a b");
        assert_eq!(strip_markers("x\u{E200}unterminated"), "xunterminated");
        assert_eq!(strip_markers("plain"), "plain");
        assert_eq!(strip_markers("\u{E205}z"), "z");
    }

    #[test]
    fn derived_uuids_are_stable_and_distinct() {
        let a = derive_uuid("k", "conv", "node-1");
        assert_eq!(a, derive_uuid("k", "conv", "node-1"));
        assert_ne!(a, derive_uuid("k", "conv", "node-2"));
        assert_ne!(a, derive_uuid("k", "conv2", "node-1"));
    }

    #[test]
    fn title_truncation_is_char_safe() {
        let long = "é".repeat(100);
        let t = truncate_title(&long);
        assert!(t.chars().count() <= 52);
        assert!(t.ends_with('…'));
        assert_eq!(truncate_title("  hi\n there "), "hi there");

        let family = "👨\u{200d}👩\u{200d}👧\u{200d}👦";
        assert_eq!(
            truncate_title(&family.repeat(60)),
            format!("{}…", family.repeat(51))
        );
    }

    #[test]
    fn strip_markers_value_is_iterative_and_depth_bounded() {
        // Normal nested structure preserves scalars, arrays, objects, and strips markers.
        let nested = serde_json::json!({
            "thoughts": [
                { "summary": "a \u{E200}cite\u{E201}b", "count": 2, "ok": true, "extra": null }
            ]
        });
        let cleaned = strip_markers_value(&nested);
        assert_eq!(
            cleaned,
            serde_json::json!({
                "thoughts": [
                    { "summary": "a b", "count": 2, "ok": true, "extra": null }
                ]
            })
        );

        // Deeply nested Value (20,000 levels) must not stack-overflow.
        let mut deep = Value::String("leaf\u{E205}".to_owned());
        for i in 0..20_000 {
            deep = if i % 2 == 0 {
                Value::Array(vec![deep])
            } else {
                let mut m = serde_json::Map::new();
                m.insert("k".to_owned(), deep);
                Value::Object(m)
            };
        }
        let result = strip_markers_value(&deep);

        // Walk the result iteratively to verify it is capped at MAX_JSON_NESTING_DEPTH.
        let mut depth = 0usize;
        let mut cursor = &result;
        loop {
            match cursor {
                Value::Array(arr) if arr.len() == 1 => {
                    depth += 1;
                    cursor = &arr[0];
                }
                Value::Object(map) if map.len() == 1 => {
                    depth += 1;
                    cursor = &map["k"];
                }
                _ => break,
            }
        }
        assert_eq!(cursor, &Value::Null);
        assert_eq!(depth, MAX_JSON_NESTING_DEPTH);

        // Iteratively unwind `deep` so serde_json's recursive Drop does not overflow the test stack.
        let mut to_drop = vec![deep];
        while let Some(v) = to_drop.pop() {
            match v {
                Value::Array(arr) => to_drop.extend(arr),
                Value::Object(map) => to_drop.extend(map.into_values()),
                _ => {}
            }
        }
    }
}
